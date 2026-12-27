//! stac source against a mock api: search, band-count filtering,
//! `next`-link pagination, lazy cog opens over range requests,
//! most-recent-first mosaicking with deflate cogs band by band, items on
//! another crs warped onto the anchor grid, and lazy per-window block
//! searches past the open bbox

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode, Uri, header};
use axum::routing::get;
use geoplumb::caps::{BandKinds, Dtype, ValueKind};
use geoplumb::element::Source;
use geoplumb::elements::{
    Composite, ItemMask, SasTokenService, StacSearch, StacSrc,
    stac::{STACK_VALUE_BUDGET, format_rfc3339},
};
use geoplumb::{Bbox, Crs, Engine, Graph, RasterChunk, TimeInterval, WindowReq};
use projicio_core::Coord3d;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::iso19111::{Criterion, WktDialect, WktLayout};
use terrano_core::{
    BandedRaster, CogParams, Compression, GeoKeyDirectory, Raster, SampleFormat, write_cog,
    write_cog_bands,
};

const CELL: f64 = 0.001;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

fn elevation(lon: f64, lat: f64) -> f64 {
    500.0 + 200.0 * (lon * 8.0).sin() * (lat * 8.0).cos()
}

/// cog over [x0, x0+cols] pixels of the shared scene. `shift` marks the
/// values so tests can tell which item won a pixel. `hole` blanks rows
/// 100..120 to nodata
fn cog(x0: usize, cols: usize, rows: usize, shift: f64, hole: bool) -> Vec<u8> {
    let mut data = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            let lon = ORIGIN_X + (x0 + col) as f64 * CELL + 0.5 * CELL;
            let lat = ORIGIN_Y - row as f64 * CELL - 0.5 * CELL;
            data.push(if hole && (100..120).contains(&row) {
                f64::NAN
            } else {
                elevation(lon, lat) + shift
            });
        }
    }
    let raster = Raster::from_vec(cols, rows, data, CELL, f64::NAN).unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &params(x0), &mut buf).unwrap();
    buf.into_inner()
}

fn params(x0: usize) -> CogParams {
    CogParams {
        tile_width: 64,
        tile_height: 64,
        overview_levels: 2,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: ORIGIN_X + x0 as f64 * CELL,
        origin_y: ORIGIN_Y,
        pixel_width: CELL,
        pixel_height: CELL,
        compression: Compression::Deflate,
        ..CogParams::default()
    }
}

const MB_BANDS: usize = 3;

/// rows band `b` of a holed multi-band item leaves as nodata. staggered
/// per band so a fill that keys every band off band 0 shows up
fn hole_rows(b: usize) -> std::ops::Range<usize> {
    let start = 100 + b * 30;
    start..start + 20
}

fn mb_value(b: usize, lon: f64, lat: f64, shift: f64) -> f64 {
    elevation(lon, lat) * (b as f64 + 1.0) + shift
}

/// the multi-band twin of `cog`: `bands` planes, each a scaled copy of the
/// scene, each with its own nodata rows when `hole` is set
fn cog_mb(x0: usize, cols: usize, rows: usize, shift: f64, hole: bool, bands: usize) -> Vec<u8> {
    let planes = (0..bands)
        .map(|b| {
            let mut data = Vec::with_capacity(cols * rows);
            for row in 0..rows {
                for col in 0..cols {
                    let lon = ORIGIN_X + (x0 + col) as f64 * CELL + 0.5 * CELL;
                    let lat = ORIGIN_Y - row as f64 * CELL - 0.5 * CELL;
                    data.push(if hole && hole_rows(b).contains(&row) {
                        f64::NAN
                    } else {
                        mb_value(b, lon, lat, shift)
                    });
                }
            }
            Raster::from_vec(cols, rows, data, CELL, f64::NAN).unwrap()
        })
        .collect();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog_bands(&BandedRaster::new(planes).unwrap(), &params(x0), &mut buf).unwrap();
    buf.into_inner()
}

struct Mock {
    base: String,
    cogs: std::collections::HashMap<String, Vec<u8>>,
    features: Mutex<Vec<serde_json::Value>>,
    /// http requests to /search, so a paged search counts more than one
    searches: AtomicUsize,
}

fn item(id: &str, dt: &str, href: &str, bbox: [f64; 4], epsg: u32) -> serde_json::Value {
    serde_json::json!({
        "id": id,
        "bbox": bbox,
        "properties": { "datetime": dt, "proj:epsg": epsg },
        "assets": { "data": { "href": href } }
    })
}

/// same, with the asset declaring `raster:bands`
fn banded_item(
    id: &str,
    dt: &str,
    href: &str,
    bbox: [f64; 4],
    epsg: u32,
    bands: usize,
) -> serde_json::Value {
    let mut f = item(id, dt, href, bbox, epsg);
    let decl: Vec<serde_json::Value> = (0..bands)
        .map(|b| serde_json::json!({ "name": format!("b{b}") }))
        .collect();
    f["assets"]["data"]["raster:bands"] = serde_json::Value::Array(decl);
    f
}

fn longitude_ranges(bbox: &[f64]) -> Vec<(f64, f64)> {
    match bbox[0] > bbox[2] {
        true => vec![(bbox[0], 180.0), (-180.0, bbox[2])],
        false => vec![(bbox[0], bbox[2])],
    }
}

/// filters by the bbox param and pages at the limit param, like a real
/// api: each page past the first is reached through a `next` link, so
/// both the lazy block searches and pagination are exercised
async fn serve_search(
    State(mock): State<Arc<Mock>>,
    Query(params): Query<std::collections::HashMap<String, String>>,
) -> ([(&'static str, &'static str); 1], String) {
    mock.searches.fetch_add(1, Ordering::SeqCst);
    let q: Vec<f64> = params["bbox"]
        .split(',')
        .map(|v| v.parse().unwrap())
        .collect();
    let limit: usize = params["limit"].parse().unwrap();
    let page: usize = params.get("page").map_or(0, |v| v.parse().unwrap());
    // the api's interval is closed at both ends, and every datetime here
    // is fixed-width utc, so string order is time order
    let time = params.get("datetime").map(|dt| {
        let (start, end) = dt.split_once('/').unwrap();
        (start.to_string(), end.to_string())
    });
    let features = mock.features.lock().unwrap();
    let matching: Vec<&serde_json::Value> = features
        .iter()
        .filter(|f| {
            let b: Vec<f64> = f["bbox"]
                .as_array()
                .unwrap()
                .iter()
                .map(|v| v.as_f64().unwrap())
                .collect();
            let b = match b[..] {
                [west, south, _, east, north, _] => vec![west, south, east, north],
                _ => b,
            };
            let dt = f["properties"]["datetime"].as_str().unwrap_or_default();
            let in_time = time
                .as_ref()
                .is_none_or(|(start, end)| dt >= start.as_str() && dt <= end.as_str());
            let same_longitudes = longitude_ranges(&b).iter().any(|b| {
                longitude_ranges(&q)
                    .iter()
                    .any(|q| b.0 <= q.1 && b.1 >= q.0)
            });
            in_time && same_longitudes && b[1] <= q[3] && b[3] >= q[1]
        })
        .collect();
    let hits: Vec<&serde_json::Value> = matching
        .iter()
        .skip(page * limit)
        .take(limit)
        .copied()
        .collect();
    let mut body = serde_json::json!({ "type": "FeatureCollection", "features": hits });
    if (page + 1) * limit < matching.len() {
        let mut next = params.clone();
        next.insert("page".into(), (page + 1).to_string());
        let qs: Vec<String> = next.iter().map(|(k, v)| format!("{k}={v}")).collect();
        body["links"] = serde_json::json!([
            { "rel": "self", "href": format!("{}/search", mock.base) },
            { "rel": "next", "href": format!("{}/search?{}", mock.base, qs.join("&")) },
        ]);
    }
    ([("content-type", "application/geo+json")], body.to_string())
}

async fn serve_cog(
    State(mock): State<Arc<Mock>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    let Some(bytes) = mock.cogs.get(&name) else {
        return (StatusCode::NOT_FOUND, Vec::new());
    };
    let Some(range) = headers.get(header::RANGE) else {
        return (StatusCode::OK, bytes.clone());
    };
    let spec = range.to_str().unwrap().trim_start_matches("bytes=");
    let (s, e) = spec.split_once('-').unwrap();
    let (s, e): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
    (
        StatusCode::PARTIAL_CONTENT,
        bytes[s..=e.min(bytes.len() - 1)].to_vec(),
    )
}

type Scene = (
    std::collections::HashMap<String, Vec<u8>>,
    Vec<serde_json::Value>,
);

async fn bind_mock(build: impl FnOnce(&str) -> Scene) -> (tokio::net::TcpListener, Arc<Mock>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let base = format!("http://{addr}");
    let (cogs, features) = build(&base);
    let mock = Arc::new(Mock {
        base,
        cogs,
        features: Mutex::new(features),
        searches: AtomicUsize::new(0),
    });
    (listener, mock)
}

async fn start_mock_with(build: impl FnOnce(&str) -> Scene) -> (String, Arc<Mock>) {
    let (listener, mock) = bind_mock(build).await;
    let base = mock.base.clone();
    let app = axum::Router::new()
        .route("/search", get(serve_search))
        .route("/cog/{name}", get(serve_cog))
        .with_state(mock.clone());
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, mock)
}

async fn start_mock() -> (String, Arc<Mock>) {
    start_mock_declaring(|_| {}).await
}

async fn start_mock_declaring(declare: impl Fn(&mut serde_json::Value)) -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        // the 2024 pair covers lon 7.0..7.3 (with a nodata hole) and 7.3..7.6
        cogs.insert("left.tif".into(), cog(0, 300, 400, 0.0, true));
        cogs.insert("right.tif".into(), cog(300, 300, 400, 0.0, false));
        // the 2020 item covers everything, values shifted so wins are visible
        cogs.insert("old.tif".into(), cog(0, 600, 400, 1000.0, false));
        let mut features = vec![
            item(
                "old",
                "2020-01-01T00:00:00Z",
                &format!("{base}/cog/old.tif"),
                [7.0, 46.6, 7.6, 47.0],
                4326,
            ),
            item(
                "left",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/left.tif"),
                [7.0, 46.6, 7.3, 47.0],
                4326,
            ),
            item(
                "right",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/right.tif"),
                [7.3, 46.6, 7.6, 47.0],
                4326,
            ),
        ];
        for feature in &mut features {
            declare(feature);
        }
        (cogs, features)
    })
    .await
}

/// four overlapping single-band items so a pixel can be three deep: old
/// (+1000) covers everything, mid (+100) the middle, and the 2024 pair
/// the two halves, left holing out rows 100..120. the shifts are spaced
/// unevenly on purpose, so a median cannot pass as a mean
async fn start_composite_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("c_old.tif".into(), cog(0, 600, 400, 1000.0, false));
        cogs.insert("c_mid.tif".into(), cog(100, 400, 400, 100.0, false));
        cogs.insert("c_left.tif".into(), cog(0, 300, 400, 0.0, true));
        cogs.insert("c_right.tif".into(), cog(300, 300, 400, 0.0, false));
        let features = vec![
            item(
                "c_left",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/c_left.tif"),
                [7.0, 46.6, 7.3, 47.0],
                4326,
            ),
            item(
                "c_right",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/c_right.tif"),
                [7.3, 46.6, 7.6, 47.0],
                4326,
            ),
            item(
                "c_mid",
                "2022-01-01T00:00:00Z",
                &format!("{base}/cog/c_mid.tif"),
                [7.1, 46.6, 7.5, 47.0],
                4326,
            ),
            item(
                "c_old",
                "2020-01-01T00:00:00Z",
                &format!("{base}/cog/c_old.tif"),
                [7.0, 46.6, 7.6, 47.0],
                4326,
            ),
        ];
        (cogs, features)
    })
    .await
}

/// the same scene in three bands, plus a single-band item the band filter
/// must drop. the newest items hole out different rows in each band
async fn start_mb_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert(
            "mb_left.tif".into(),
            cog_mb(0, 300, 400, 0.0, true, MB_BANDS),
        );
        cogs.insert(
            "mb_right.tif".into(),
            cog_mb(300, 300, 400, 0.0, false, MB_BANDS),
        );
        cogs.insert(
            "mb_old.tif".into(),
            cog_mb(0, 600, 400, 1000.0, false, MB_BANDS),
        );
        cogs.insert("mb_mono.tif".into(), cog_mb(0, 600, 400, 5000.0, false, 1));
        let features = vec![
            banded_item(
                "mb_left",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/mb_left.tif"),
                [7.0, 46.6, 7.3, 47.0],
                4326,
                MB_BANDS,
            ),
            banded_item(
                "mb_right",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/mb_right.tif"),
                [7.3, 46.6, 7.6, 47.0],
                4326,
                MB_BANDS,
            ),
            banded_item(
                "mb_old",
                "2020-01-01T00:00:00Z",
                &format!("{base}/cog/mb_old.tif"),
                [7.0, 46.6, 7.6, 47.0],
                4326,
                MB_BANDS,
            ),
            banded_item(
                "mb_mono",
                "2018-01-01T00:00:00Z",
                &format!("{base}/cog/mb_mono.tif"),
                [7.0, 46.6, 7.6, 47.0],
                4326,
                1,
            ),
        ];
        (cogs, features)
    })
    .await
}

async fn open_src(base: &str) -> StacSrc {
    let search = StacSearch::new(base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn open_anchors_the_grid_on_the_newest_item() {
    let (base, _mock) = start_mock().await;
    let src = open_src(&base).await;
    assert_eq!(src.item_count(), 3);
    let g = src.grid();
    assert!((g.base_resolution - CELL).abs() < 1e-15);
    assert_eq!(*src.crs(), Crs::wgs84());
}

/// spans the left/right item seam at lon 7.3 and the left item's holes
const SEAM: WindowReq = WindowReq {
    bbox: Bbox {
        min_x: 7.2,
        max_x: 7.4,
        max_y: ORIGIN_Y - 0.05,
        min_y: ORIGIN_Y - 0.15,
    },
    resolution: CELL,
    time: None,
};

/// every pixel is the 2024 value except in the left item's hole, where the
/// shifted 2020 value shows through
fn assert_seam_mosaic(chunk: &RasterChunk) {
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    let res = chunk.resolution;
    for row in 0..band.height() {
        for col in 0..band.width() {
            let x = chunk.bbox.min_x + (col as f64 + 0.5) * res;
            let y = chunk.bbox.max_y - (row as f64 + 0.5) * res;
            if !(7.2..=7.4).contains(&x) || !(ORIGIN_Y - 0.15..=ORIGIN_Y - 0.05).contains(&y) {
                continue;
            }
            let got = band.data()[row * band.width() + col];
            let scene_row = ((ORIGIN_Y - y) / CELL - 0.5).round() as usize;
            let in_hole = x < 7.3 && (100..120).contains(&scene_row);
            let expected = elevation(x, y) + if in_hole { 1000.0 } else { 0.0 };
            assert!(
                (got - expected).abs() < 1e-6,
                "({x:.4},{y:.4}) hole={in_hole}: {got} vs {expected}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn recent_items_win_and_old_fills_their_holes() {
    let (base, _mock) = start_mock().await;
    let src = open_src(&base).await;
    let mut g = Graph::new();
    let n = g.add_source(Box::new(src));
    let engine = Engine::new(g, 64 << 20).unwrap();
    let chunk = engine.pull(n, SEAM).await.unwrap().into_raster().unwrap();
    assert_seam_mosaic(&chunk);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn items_with_a_null_datetime_are_ordered_by_their_end_then_their_start() {
    let (base, _mock) = start_mock_declaring(|f| {
        let dates = match f["id"].as_str().unwrap() {
            "left" => serde_json::json!({
                "start_datetime": "2019-01-01T00:00:00Z",
                "end_datetime": "2024-06-01T00:00:00Z",
            }),
            "right" => serde_json::json!({ "start_datetime": "2024-05-01T00:00:00Z" }),
            _ => return,
        };
        f["properties"]["datetime"] = serde_json::Value::Null;
        let properties = f["properties"].as_object_mut().unwrap();
        properties.extend(dates.as_object().unwrap().clone());
    })
    .await;
    let src = open_src(&base).await;
    let chunk = src.read(&SEAM).await.unwrap().into_raster().unwrap();
    assert_seam_mosaic(&chunk);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_item_with_no_date_is_skipped() {
    let (base, _mock) = start_mock_declaring(|f| {
        if f["id"] == "old" {
            f["properties"]["datetime"] = serde_json::Value::Null;
        }
    })
    .await;
    assert_eq!(open_src(&base).await.item_count(), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_bbox_with_heights_covers_the_ground_of_one_without() {
    let (base, _mock) = start_mock_declaring(|f| {
        let corners = f["bbox"].as_array_mut().unwrap();
        corners.insert(2, serde_json::json!(200.0));
        corners.push(serde_json::json!(4500.0));
    })
    .await;
    let src = open_src(&base).await;
    let chunk = src.read(&SEAM).await.unwrap().into_raster().unwrap();
    assert_seam_mosaic(&chunk);
}

fn without_projection_fields(f: &mut serde_json::Value) {
    f["properties"].as_object_mut().unwrap().remove("proj:epsg");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_item_with_no_crs_field_is_skipped_and_the_rest_composite() {
    let (base, _mock) = start_mock_declaring(|f| {
        if f["id"] == "old" {
            without_projection_fields(f);
        }
    })
    .await;
    let src = open_src(&base).await;
    assert_eq!(src.item_count(), 2, "the item with no crs was kept");
    let chunk = src.read(&SEAM).await.unwrap().into_raster().unwrap();
    assert_seam_at(&chunk, |in_hole| match in_hole {
        true => f64::NAN,
        false => 0.0,
    });
}

/// a pull carrying an interval overrides the source's own datetime, and
/// each interval gets its own block searches and its own item set: the
/// 2024 window is the recent pair with the left item's hole left open,
/// the 2020 window is the older item alone
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pull_time_picks_the_items_and_keys_the_block_cache() {
    let (base, mock) = start_mock().await;
    let src = open_src(&base).await;
    assert_eq!(mock.searches.load(Ordering::SeqCst), 1);

    let recent = SEAM.with_time(Some(
        TimeInterval::parse("2024-01-01T00:00:00Z/2025-01-01T00:00:00Z").unwrap(),
    ));
    let older = SEAM.with_time(Some(
        TimeInterval::parse("2019-06-01T00:00:00Z/2020-06-01T00:00:00Z").unwrap(),
    ));

    let chunk = src.read(&recent).await.unwrap().into_raster().unwrap();
    assert_eq!(mock.searches.load(Ordering::SeqCst), 2);
    assert_seam_at(&chunk, |in_hole| match in_hole {
        // nothing older is in this interval to patch the hole
        true => f64::NAN,
        false => 0.0,
    });

    let chunk = src.read(&older).await.unwrap().into_raster().unwrap();
    assert_eq!(mock.searches.load(Ordering::SeqCst), 3);
    assert_seam_at(&chunk, |_| 1000.0);

    // each interval's block is searched once, and the two item sets stay
    // apart: the recent window is still hole-free of the older item
    let chunk = src.read(&recent).await.unwrap().into_raster().unwrap();
    assert_eq!(
        mock.searches.load(Ordering::SeqCst),
        3,
        "the block was searched twice at one time"
    );
    assert_seam_at(&chunk, |in_hole| match in_hole {
        true => f64::NAN,
        false => 0.0,
    });
    // the two searches shared one copy of the items they both matched
    assert_eq!(src.item_count(), 3);
}

async fn open_with_one_sun(
    elevation_of: fn(&str) -> Option<f64>,
    datetime: &str,
) -> geoplumb::Result<StacSrc> {
    let (base, _mock) = start_mock_declaring(|feature| {
        let id = feature["id"].as_str().unwrap().to_string();
        if let Some(elevation) = elevation_of(&id) {
            feature["properties"]["view:sun_elevation"] = elevation.into();
            feature["properties"]["view:sun_azimuth"] = 150.0.into();
        }
    })
    .await;
    let mut search = StacSearch::new(&base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    search.datetime = Some(datetime.into());
    search.needs_one_sun_position = true;
    tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_sun_position_is_the_one_every_scene_shares() {
    const EVERY_YEAR: &str = "2019-06-01T00:00:00Z/2025-01-01T00:00:00Z";
    const LAST_YEAR: &str = "2024-01-01T00:00:00Z/2025-01-01T00:00:00Z";
    let by_year = |id: &str| Some(if id == "old" { 30.0 } else { 35.5 });

    let src = open_with_one_sun(by_year, LAST_YEAR).await.unwrap();
    let sun = src.sun_position().unwrap();
    assert_eq!((sun.zenith_degrees, sun.azimuth_degrees), (54.5, 150.0));
    src.read(&SEAM).await.unwrap();
    let older = SEAM.with_time(Some(
        TimeInterval::parse("2019-06-01T00:00:00Z/2020-06-01T00:00:00Z").unwrap(),
    ));
    let error = src.read(&older).await.expect_err("another sun was used");
    assert!(error.to_string().contains("old.tif"), "{error}");

    for (elevation_of, expected) in [
        (by_year as fn(&str) -> Option<f64>, "different sun angles"),
        (|_: &str| None, "view:sun_elevation"),
    ] {
        let error = open_with_one_sun(elevation_of, EVERY_YEAR)
            .await
            .err()
            .expect(expected);
        assert!(error.to_string().contains(expected), "{error}");
    }
}

/// the seam window with a per-pixel shift over the scene, `None` where the
/// pixel should have no value at all
fn assert_seam_at(chunk: &RasterChunk, shift: impl Fn(bool) -> f64) {
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    let res = chunk.resolution;
    for row in 0..band.height() {
        for col in 0..band.width() {
            let x = chunk.bbox.min_x + (col as f64 + 0.5) * res;
            let y = chunk.bbox.max_y - (row as f64 + 0.5) * res;
            let got = band.data()[row * band.width() + col];
            let scene_row = ((ORIGIN_Y - y) / CELL - 0.5).round() as usize;
            let shift = shift(x < 7.3 && (100..120).contains(&scene_row));
            if shift.is_nan() {
                assert!(got.is_nan(), "({x:.4},{y:.4}): {got} should be nodata");
                continue;
            }
            let expected = elevation(x, y) + shift;
            assert!(
                (got - expected).abs() < 1e-6,
                "({x:.4},{y:.4}): {got} vs {expected}"
            );
        }
    }
}

/// the open bbox is only an anchor: a pull past it finds its items
/// through a lazy block search, and the blocks are searched once
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn pulls_past_the_open_bbox_search_lazily_and_cache_blocks() {
    let (base, mock) = start_mock().await;
    let search = StacSearch::new(&base, "test-dem", "data", [7.0, 46.6, 7.2, 47.0]);
    let src = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap();
    // the right item starts at lon 7.3, outside the open bbox
    assert_eq!(src.item_count(), 2);
    assert_eq!(mock.searches.load(Ordering::SeqCst), 1);

    let req = WindowReq {
        bbox: Bbox {
            min_x: 7.35,
            max_x: 7.45,
            max_y: 46.95,
            min_y: 46.85,
        },
        resolution: CELL,
        time: None,
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!(src.item_count(), 3, "the right item was not discovered");
    assert_eq!(mock.searches.load(Ordering::SeqCst), 2);

    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    for row in 0..band.height() {
        for col in 0..band.width() {
            let x = req.bbox.min_x + (col as f64 + 0.5) * CELL;
            let y = req.bbox.max_y - (row as f64 + 0.5) * CELL;
            let got = band.data()[row * band.width() + col];
            // the 2024 right item wins over the shifted 2020 item
            let expected = elevation(x, y);
            assert!(
                (got - expected).abs() < 1e-6,
                "({x:.4},{y:.4}): {got} vs {expected}"
            );
        }
    }

    // another window in the same block reuses the cached search
    let again = WindowReq {
        bbox: Bbox {
            min_x: 7.05,
            max_x: 7.15,
            max_y: 46.95,
            min_y: 46.85,
        },
        resolution: CELL,
        time: None,
    };
    src.read(&again).await.unwrap();
    assert_eq!(
        mock.searches.load(Ordering::SeqCst),
        2,
        "block searched twice"
    );
}

/// a page-sized search used to fail the pull rather than serve partial
/// coverage. now it follows the api's `next` links, so a page size of one
/// finds every item and the mosaic is the same as an unpaged search
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn searches_spanning_pages_still_cover_the_window() {
    let (base, mock) = start_mock().await;
    let mut search = StacSearch::new(&base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    search.limit = 1;
    let src = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap();
    // three features over the anchor bbox, one per page
    assert_eq!(src.item_count(), 3);
    assert_eq!(
        mock.searches.load(Ordering::SeqCst),
        3,
        "the open search did not page"
    );

    let mut g = Graph::new();
    let n = g.add_source(Box::new(src));
    let engine = Engine::new(g, 64 << 20).unwrap();
    let chunk = engine.pull(n, SEAM).await.unwrap().into_raster().unwrap();
    assert_seam_mosaic(&chunk);
}

/// past the accumulation cap a search is asking for a mosaic of thousands
/// of items, so it fails loud instead of paging on
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_past_the_item_cap_fails_loud() {
    let (base, _mock) = start_mock_with(|base| {
        let features = (0..1200)
            .map(|i| {
                item(
                    &format!("f{i}"),
                    "2024-01-01T00:00:00Z",
                    &format!("{base}/cog/f{i}.tif"),
                    [7.0, 46.6, 7.6, 47.0],
                    4326,
                )
            })
            .collect();
        (std::collections::HashMap::new(), features)
    })
    .await;
    let search = StacSearch::new(&base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    let opened = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap();
    let err = match opened {
        Ok(_) => panic!("the item cap did not fire"),
        Err(e) => e,
    };
    assert!(err.to_string().contains("1000 items"), "{err}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn search_filters_band_count_and_anchors_it() {
    let (base, _mock) = start_mb_mock().await;
    let search = StacSearch::new(&base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    let src = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap();
    // the single-band item is filtered, three three-band items remain
    assert_eq!(src.item_count(), 3);
    assert_eq!(src.bands(), MB_BANDS as u16);

    let mut g = Graph::new();
    let n = g.add_source(Box::new(src));
    let engine = Engine::new(g, 64 << 20).unwrap();
    assert_eq!(engine.caps(n).raster().bands, MB_BANDS as u16);
}

/// the newest item holes out different rows in each band, so each band is
/// filled from the older item independently
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_band_mosaic_fills_holes_per_band() {
    let (base, _mock) = start_mb_mock().await;
    let search = StacSearch::new(&base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    let src = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap();
    let mut g = Graph::new();
    let n = g.add_source(Box::new(src));
    let engine = Engine::new(g, 64 << 20).unwrap();

    // spans the seam at lon 7.3 and all three per-band hole ranges
    let req = WindowReq {
        bbox: Bbox {
            min_x: 7.2,
            max_x: 7.4,
            max_y: ORIGIN_Y - 0.05,
            min_y: ORIGIN_Y - 0.20,
        },
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(n, req).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), MB_BANDS);
    let res = chunk.resolution;
    let mut holes_hit = 0;
    for (bi, band) in chunk.bands.bands().iter().enumerate() {
        let band = band.to_raster().unwrap();
        for row in 0..band.height() {
            for col in 0..band.width() {
                let x = chunk.bbox.min_x + (col as f64 + 0.5) * res;
                let y = chunk.bbox.max_y - (row as f64 + 0.5) * res;
                if !(7.2..=7.4).contains(&x) || !(ORIGIN_Y - 0.20..=ORIGIN_Y - 0.05).contains(&y) {
                    continue;
                }
                let got = band.data()[row * band.width() + col];
                let scene_row = ((ORIGIN_Y - y) / CELL - 0.5).round() as usize;
                let in_hole = x < 7.3 && hole_rows(bi).contains(&scene_row);
                holes_hit += usize::from(in_hole);
                let expected = mb_value(bi, x, y, if in_hole { 1000.0 } else { 0.0 });
                assert!(
                    (got - expected).abs() < 1e-6,
                    "band {bi} ({x:.4},{y:.4}) hole={in_hole}: {got} vs {expected}"
                );
            }
        }
    }
    assert!(holes_hit > 1000, "the window missed the holes");
}

/// item whose bands live in one cog per asset, sentinel-2 style
fn asset_item(
    id: &str,
    dt: &str,
    assets: &[(&str, String)],
    bbox: [f64; 4],
    epsg: u32,
) -> serde_json::Value {
    let mut f = serde_json::json!({
        "id": id,
        "bbox": bbox,
        "properties": { "datetime": dt, "proj:epsg": epsg },
        "assets": {}
    });
    for (key, href) in assets {
        f["assets"][key] = serde_json::json!({ "href": href });
    }
    f
}

/// nir values sit 5000 over red everywhere, so band order is visible
const NIR_SHIFT: f64 = 5000.0;

/// per-band-asset scene: the 2024 pair carries red and nir cogs, red left
/// holed, the 2020 item covers everything shifted by 1000, and one item
/// only has a red asset
async fn start_asset_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("r_left.tif".into(), cog(0, 300, 400, 0.0, true));
        cogs.insert("n_left.tif".into(), cog(0, 300, 400, NIR_SHIFT, false));
        cogs.insert("r_right.tif".into(), cog(300, 300, 400, 0.0, false));
        cogs.insert("n_right.tif".into(), cog(300, 300, 400, NIR_SHIFT, false));
        cogs.insert("r_old.tif".into(), cog(0, 600, 400, 1000.0, false));
        cogs.insert(
            "n_old.tif".into(),
            cog(0, 600, 400, NIR_SHIFT + 1000.0, false),
        );
        let features = vec![
            asset_item(
                "a_left",
                "2024-06-01T00:00:00Z",
                &[
                    ("red", format!("{base}/cog/r_left.tif")),
                    ("nir", format!("{base}/cog/n_left.tif")),
                ],
                [7.0, 46.6, 7.3, 47.0],
                4326,
            ),
            asset_item(
                "a_right",
                "2024-06-01T00:00:00Z",
                &[
                    ("red", format!("{base}/cog/r_right.tif")),
                    ("nir", format!("{base}/cog/n_right.tif")),
                ],
                [7.3, 46.6, 7.6, 47.0],
                4326,
            ),
            asset_item(
                "a_old",
                "2020-01-01T00:00:00Z",
                &[
                    ("red", format!("{base}/cog/r_old.tif")),
                    ("nir", format!("{base}/cog/n_old.tif")),
                ],
                [7.0, 46.6, 7.6, 47.0],
                4326,
            ),
            asset_item(
                "a_partial",
                "2025-01-01T00:00:00Z",
                &[("red", format!("{base}/cog/r_old.tif"))],
                [7.0, 46.6, 7.6, 47.0],
                4326,
            ),
        ];
        (cogs, features)
    })
    .await
}

async fn open_assets(base: &str, assets: &[&str]) -> Result<StacSrc, geoplumb::Error> {
    let mut search = StacSearch::new(base, "test-s2", "red", [7.0, 46.6, 7.6, 47.0]);
    search.assets = assets.iter().map(|a| a.to_string()).collect();
    tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
}

/// per-band assets stack into one raster in asset order, items missing an
/// asset are skipped, and the mosaic still fills each band independently:
/// the newest red is holed and fills from the old item, nir is not
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_asset_cogs_stack_in_asset_order() {
    let (base, _mock) = start_asset_mock().await;
    let src = open_assets(&base, &["red", "nir"]).await.unwrap();
    // the partial item lacks a nir asset, three full items remain
    assert_eq!(src.item_count(), 3);
    assert_eq!(src.bands(), 2);

    let chunk = src.read(&SEAM).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), 2);
    let mut in_hole = 0;
    each_pixel(&chunk, |bi, x, y, got| {
        let holed = x < 7.3 && (100..120).contains(&scene_row(y));
        let expected = match bi {
            // red: the 2024 pair, with the old item showing in the hole
            0 => elevation(x, y) + if holed { 1000.0 } else { 0.0 },
            // nir: nothing holed, the 2024 pair everywhere
            _ => elevation(x, y) + NIR_SHIFT,
        };
        in_hole += usize::from(holed && bi == 0);
        close(got, expected, (x, y));
    });
    assert!(in_hole > 1000, "the window missed the red hole");
}

#[derive(Debug, PartialEq)]
enum GatedCogEvent {
    NirRequested,
    RedAnswered,
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_asset_that_fails_to_open_is_named_with_its_href() {
    let (base, _mock) = start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("red.tif".into(), cog(0, 600, 400, 0.0, false));
        let features = vec![asset_item(
            "missing_nir",
            "2024-06-01T00:00:00Z",
            &[
                ("red", format!("{base}/cog/red.tif")),
                ("nir", format!("{base}/cog/absent.tif")),
            ],
            [7.0, 46.6, 7.6, 47.0],
            4326,
        )];
        (cogs, features)
    })
    .await;
    let error = open_assets(&base, &["red", "nir"])
        .await
        .err()
        .expect("the nir cog answers 404");
    let message = error.to_string();
    assert!(
        message.contains(&format!("asset nir at {base}/cog/absent.tif")),
        "{message}"
    );
}

/// cog server that, once armed, holds every red range until nir has been
/// asked for, logging both in the order they happen
struct AssetGate {
    mock: Arc<Mock>,
    armed: AtomicBool,
    nir_requested: tokio::sync::watch::Sender<bool>,
    events: Mutex<Vec<GatedCogEvent>>,
}

const GATED_RED: &str = "g_red.tif";
const GATED_NIR: &str = "g_nir.tif";
const NIR_WAIT: std::time::Duration = std::time::Duration::from_secs(2);

async fn serve_gated_cog(
    State(gate): State<Arc<AssetGate>>,
    Path(name): Path<String>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    let armed = gate.armed.load(Ordering::SeqCst);
    if armed && name == GATED_NIR {
        gate.events
            .lock()
            .unwrap()
            .push(GatedCogEvent::NirRequested);
        gate.nir_requested.send_replace(true);
    }
    if armed && name == GATED_RED {
        let mut requested = gate.nir_requested.subscribe();
        // red answers after the wait either way, so a sequential read fails the order check instead of hanging
        let _ = tokio::time::timeout(NIR_WAIT, requested.wait_for(|seen| *seen)).await;
    }
    let response = serve_cog(State(gate.mock.clone()), Path(name.clone()), headers).await;
    if armed && name == GATED_RED {
        gate.events.lock().unwrap().push(GatedCogEvent::RedAnswered);
    }
    response
}

/// one item with a red and a nir asset, served through the gate
async fn start_gated_asset_mock() -> (String, Arc<AssetGate>) {
    let (listener, mock) = bind_mock(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert(GATED_RED.into(), cog(0, 300, 400, 0.0, false));
        cogs.insert(GATED_NIR.into(), cog(0, 300, 400, NIR_SHIFT, false));
        let features = vec![asset_item(
            "g_item",
            "2024-06-01T00:00:00Z",
            &[
                ("red", format!("{base}/cog/{GATED_RED}")),
                ("nir", format!("{base}/cog/{GATED_NIR}")),
            ],
            [7.0, 46.6, 7.3, 47.0],
            4326,
        )];
        (cogs, features)
    })
    .await;
    let gate = Arc::new(AssetGate {
        mock: mock.clone(),
        armed: AtomicBool::new(false),
        nir_requested: tokio::sync::watch::Sender::new(false),
        events: Mutex::new(Vec::new()),
    });
    let app = axum::Router::new()
        .route("/search", get(serve_search))
        .with_state(mock.clone())
        .merge(
            axum::Router::new()
                .route("/cog/{name}", get(serve_gated_cog))
                .with_state(gate.clone()),
        );
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (mock.base.clone(), gate)
}

/// the assets of one item read in parallel: nir is asked for while red's
/// read is still waiting on its response, and the bands stay in order
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn assets_of_one_item_read_in_parallel() {
    let (base, gate) = start_gated_asset_mock().await;
    let src = open_assets(&base, &["red", "nir"]).await.unwrap();
    gate.armed.store(true, Ordering::SeqCst);

    let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), 2);
    each_pixel(&chunk, |bi, x, y, got| {
        let shift = if bi == 0 { 0.0 } else { NIR_SHIFT };
        close(got, elevation(x, y) + shift, (x, y));
    });

    let events = gate.events.lock().unwrap();
    let nir_requested = events
        .iter()
        .position(|e| *e == GatedCogEvent::NirRequested);
    let red_answered = events.iter().position(|e| *e == GatedCogEvent::RedAnswered);
    // a sequential loop answers red after the wait times out and only then asks for nir
    assert!(
        nir_requested.is_some() && red_answered.is_some() && nir_requested < red_answered,
        "assets did not overlap: {events:?}"
    );
}

async fn open_composite_over(base: &str, composite: Composite, bbox: [f64; 4]) -> StacSrc {
    let mut search = StacSearch::new(base, "test-dem", "data", bbox);
    search.composite = composite;
    tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap()
}

async fn open_composite(base: &str, composite: Composite) -> StacSrc {
    open_composite_over(base, composite, [7.0, 46.6, 7.6, 47.0]).await
}

/// walks every band and pixel of an exactly-sized read, handing the check
/// the pixel center and the value there
fn each_pixel(chunk: &RasterChunk, mut f: impl FnMut(usize, f64, f64, f64)) {
    let res = chunk.resolution;
    for (bi, band) in chunk.bands.bands().iter().enumerate() {
        let band = band.to_raster().unwrap();
        for row in 0..band.height() {
            for col in 0..band.width() {
                let x = chunk.bbox.min_x + (col as f64 + 0.5) * res;
                let y = chunk.bbox.max_y - (row as f64 + 0.5) * res;
                f(bi, x, y, band.data()[row * band.width() + col]);
            }
        }
    }
}

fn scene_row(y: f64) -> usize {
    ((ORIGIN_Y - y) / CELL - 0.5).round() as usize
}

/// lon 7.2..7.3 over rows 50..150: the left item covers it and holes out
/// rows 100..120, the old item covers all of it shifted by 1000
const OVERLAP: WindowReq = WindowReq {
    bbox: Bbox {
        min_x: 7.2,
        max_x: 7.3,
        max_y: ORIGIN_Y - 0.05,
        min_y: ORIGIN_Y - 0.15,
    },
    resolution: CELL,
    time: None,
};

fn close(got: f64, want: f64, at: (f64, f64)) {
    assert!(
        (got - want).abs() < 1e-6,
        "({:.4},{:.4}): {got} vs {want}",
        at.0,
        at.1
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn mean_averages_the_items_and_skips_their_nodata() {
    let (base, _mock) = start_mock().await;
    let src = open_composite(&base, Composite::Mean).await;
    let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
    let mut in_hole = 0;
    each_pixel(&chunk, |_, x, y, got| {
        let e = elevation(x, y);
        // outside the hole both items contribute, inside only the old one,
        // and its nodata must not drag the average toward zero
        if (100..120).contains(&scene_row(y)) {
            in_hole += 1;
            close(got, e + 1000.0, (x, y));
        } else {
            close(got, e + 500.0, (x, y));
        }
    });
    assert!(in_hole > 1000, "the window missed the hole");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn median_takes_the_middle_of_three_and_the_mean_of_two() {
    let (base, _mock) = start_composite_mock().await;
    let src = open_composite(&base, Composite::Median).await;
    assert_eq!(src.item_count(), 4);
    let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
    let (mut three_deep, mut two_deep) = (0, 0);
    each_pixel(&chunk, |_, x, y, got| {
        let e = elevation(x, y);
        if (100..120).contains(&scene_row(y)) {
            // left holed out, leaving mid and old: the mean of the two
            two_deep += 1;
            close(got, e + 550.0, (x, y));
        } else {
            // left (+0), mid (+100) and old (+1000) stack here, so the
            // middle value is mid, well away from their mean of +366.67
            three_deep += 1;
            close(got, e + 100.0, (x, y));
        }
    });
    assert!(three_deep > 1000 && two_deep > 1000, "window missed a case");

    // the same window under Mean, to pin that the two are distinct
    let src = open_composite(&base, Composite::Mean).await;
    let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
    each_pixel(&chunk, |_, x, y, got| {
        let e = elevation(x, y);
        if (100..120).contains(&scene_row(y)) {
            close(got, e + 550.0, (x, y));
        } else {
            close(got, e + 1100.0 / 3.0, (x, y));
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn min_and_max_pick_the_unshifted_and_shifted_items() {
    let (base, _mock) = start_mock().await;
    for (op, unholed, holed) in [
        (Composite::Min, 0.0, 1000.0),
        (Composite::Max, 1000.0, 1000.0),
    ] {
        let src = open_composite(&base, op).await;
        let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
        each_pixel(&chunk, |_, x, y, got| {
            let shift = if (100..120).contains(&scene_row(y)) {
                holed
            } else {
                unholed
            };
            close(got, elevation(x, y) + shift, (x, y));
        });
    }
}

/// lon 7.5..7.7 runs off the east edge of every item at 7.6, so the far
/// half has no finite value to reduce and must stay nodata
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_pixel_no_item_covers_stays_nodata() {
    let (base, _mock) = start_mock().await;
    let req = WindowReq {
        bbox: Bbox {
            min_x: 7.5,
            max_x: 7.7,
            max_y: ORIGIN_Y - 0.05,
            min_y: ORIGIN_Y - 0.15,
        },
        resolution: CELL,
        time: None,
    };
    let src = open_composite(&base, Composite::Min).await;
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let (mut covered, mut bare) = (0, 0);
    each_pixel(&chunk, |_, x, y, got| {
        if x < 7.6 {
            covered += 1;
            close(got, elevation(x, y), (x, y));
        } else {
            bare += 1;
            assert!(got.is_nan(), "({x:.4},{y:.4}) past every item: {got}");
        }
    });
    assert!(covered > 1000 && bare > 1000, "window missed a case");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_multi_band_composite_reduces_each_band_independently() {
    let (base, _mock) = start_mb_mock().await;
    let src = open_composite(&base, Composite::Mean).await;
    assert_eq!(src.bands(), MB_BANDS as u16);
    // taller than OVERLAP: the per-band holes run down to row 180
    let req = WindowReq {
        bbox: Bbox {
            min_y: ORIGIN_Y - 0.20,
            ..OVERLAP.bbox
        },
        ..OVERLAP
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), MB_BANDS);
    let mut holes_hit = [0usize; MB_BANDS];
    each_pixel(&chunk, |bi, x, y, got| {
        // each band holes out its own rows, so the band that falls back to
        // the old item alone differs row by row
        let shift = if hole_rows(bi).contains(&scene_row(y)) {
            holes_hit[bi] += 1;
            1000.0
        } else {
            500.0
        };
        close(got, mb_value(bi, x, y, shift), (x, y));
    });
    assert!(
        holes_hit.iter().all(|&n| n > 1000),
        "a band's hole was missed: {holes_hit:?}"
    );
}

/// seventy co-located items, one per day, shifts spaced unevenly so a
/// scrambled read order or a dropped item shows in the reduce
async fn start_deep_stack_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        let mut features = Vec::new();
        for i in 0..70usize {
            let name = format!("stack_{i}.tif");
            cogs.insert(name.clone(), cog(0, 64, 64, (i * i) as f64, false));
            features.push(item(
                &format!("stack_{i}"),
                &format!("2024-{:02}-{:02}T00:00:00Z", i / 28 + 1, i % 28 + 1),
                &format!("{base}/cog/{name}"),
                [7.0, 46.936, 7.064, 47.0],
                4326,
            ));
        }
        (cogs, features)
    })
    .await
}

/// the deep stack's full footprint
const STACK: WindowReq = WindowReq {
    bbox: Bbox {
        min_x: 7.0,
        max_x: 7.064,
        max_y: ORIGIN_Y,
        min_y: ORIGIN_Y - 0.064,
    },
    resolution: CELL,
    time: None,
};

/// a stack deeper than the parallel read cap, so the reads span more than
/// one wave of permits
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stack_deeper_than_the_read_cap_reduces_and_fills_in_order() {
    let (base, _mock) = start_deep_stack_mock().await;
    let src = open_composite(&base, Composite::Median).await;
    assert_eq!(src.item_count(), 70);
    let chunk = src.read(&STACK).await.unwrap().into_raster().unwrap();
    each_pixel(&chunk, |_, x, y, got| {
        // shifts are 0,1,4,..,4761: the median of the seventy is 1190.5
        close(got, elevation(x, y) + 1190.5, (x, y));
    });

    let src = open_composite(&base, Composite::Latest).await;
    let chunk = src.read(&STACK).await.unwrap().into_raster().unwrap();
    each_pixel(&chunk, |_, x, y, got| {
        // every item covers every pixel, the newest must win them all
        close(got, elevation(x, y) + 4761.0, (x, y));
    });

    // the folding reducers see the same stack one wave at a time, so a fold
    // reset or dropped at a wave boundary shows here and nowhere shallower
    let src = open_composite(&base, Composite::Mean).await;
    let chunk = src.read(&STACK).await.unwrap().into_raster().unwrap();
    each_pixel(&chunk, |_, x, y, got| {
        // the shifts are the squares 0..69, whose mean is 1598.5
        close(got, elevation(x, y) + 1598.5, (x, y));
    });

    let src = open_composite(&base, Composite::Count).await;
    let chunk = src.read(&STACK).await.unwrap().into_raster().unwrap();
    each_pixel(&chunk, |_, _, _, got| assert_eq!(got, 70.0));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn percentile_interpolates_between_the_neighbouring_ranks() {
    let (base, _mock) = start_deep_stack_mock().await;
    // shifts are 0,1,4,..,4761, so rank 62.1 of the seventy sits a tenth of
    // the way from 3844 to 3969, a value no item carries
    for (percent, want_shift) in [(0.0, 0.0), (50.0, 1190.5), (90.0, 3856.5), (100.0, 4761.0)] {
        let src = open_composite(&base, Composite::Percentile(percent)).await;
        let chunk = src.read(&STACK).await.unwrap().into_raster().unwrap();
        each_pixel(&chunk, |_, x, y, got| {
            close(got, elevation(x, y) + want_shift, (x, y));
        });
    }
}

/// items of the wide stack, all covering the whole window, so a strip of
/// it reduces exactly the stack the whole window reduces
const WIDE_ITEMS: usize = 32;
const WIDE_COLS: usize = 512;
const WIDE_ROWS: usize = 300;

/// nodata rows of every other item, straddling the row the strips break
/// at, so a strip boundary meets a change in stack depth
const WIDE_HOLE: std::ops::Range<usize> = 250..262;

/// rows of each reference pull, shallow enough to reduce in one piece and
/// cut at a row the strips do not break at
const WIDE_HALF: usize = 150;

const WIDE_BBOX: [f64; 4] = [
    ORIGIN_X,
    ORIGIN_Y - WIDE_ROWS as f64 * CELL,
    ORIGIN_X + WIDE_COLS as f64 * CELL,
    ORIGIN_Y,
];

const WIDE: WindowReq = WindowReq {
    bbox: Bbox {
        min_x: WIDE_BBOX[0],
        min_y: WIDE_BBOX[1],
        max_x: WIDE_BBOX[2],
        max_y: WIDE_BBOX[3],
    },
    resolution: CELL,
    time: None,
};

/// `cog` over the whole wide window, holing out `WIDE_HOLE` rather than
/// the fixed rows the narrow scene holes
fn wide_cog(shift: f64, hole: bool) -> Vec<u8> {
    let mut data = Vec::with_capacity(WIDE_COLS * WIDE_ROWS);
    for row in 0..WIDE_ROWS {
        for col in 0..WIDE_COLS {
            let lon = ORIGIN_X + col as f64 * CELL + 0.5 * CELL;
            let lat = ORIGIN_Y - row as f64 * CELL - 0.5 * CELL;
            data.push(if hole && WIDE_HOLE.contains(&row) {
                f64::NAN
            } else {
                elevation(lon, lat) + shift
            });
        }
    }
    let raster = Raster::from_vec(WIDE_COLS, WIDE_ROWS, data, CELL, f64::NAN).unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &params(0), &mut buf).unwrap();
    buf.into_inner()
}

/// co-located items over a window wide enough that their stack passes what
/// a reduction holds at once, shifts spaced unevenly so a median cannot
/// pass as a mean, every other item holed
async fn start_wide_stack_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        let mut features = Vec::new();
        for i in 0..WIDE_ITEMS {
            let name = format!("wide_{i}.tif");
            cogs.insert(name.clone(), wide_cog((i * i) as f64, i % 2 == 0));
            features.push(item(
                &format!("wide_{i}"),
                &format!("2024-{:02}-{:02}T00:00:00Z", i / 28 + 1, i % 28 + 1),
                &format!("{base}/cog/{name}"),
                WIDE_BBOX,
                4326,
            ));
        }
        (cogs, features)
    })
    .await
}

/// the stack over this window holds more values than a reduction may, so
/// it reads in strips. the same rows pulled as windows that each fit take
/// the one-strip path, which is the read and the reduce a whole window did
/// before, and the two must agree pixel for pixel
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_reduction_in_strips_matches_one_in_a_single_piece() {
    const {
        assert!(
            WIDE_COLS * WIDE_ROWS * WIDE_ITEMS > STACK_VALUE_BUDGET
                && WIDE_COLS * WIDE_HALF * WIDE_ITEMS <= STACK_VALUE_BUDGET,
            "the window no longer straddles the budget it is here to cross"
        )
    };
    let (base, _mock) = start_wide_stack_mock().await;
    for (op, deep_shift, holed_shift) in [
        // shifts are the squares 0..31: the median of the thirty-two is
        // (225 + 256) / 2, and of the sixteen odd ones left in the holed
        // rows (225 + 289) / 2
        (Composite::Median, 240.5, 257.0),
        // rank 27.9 of thirty-two sits nine tenths from 729 to 784, rank
        // 13.5 of sixteen halfway from 729 to 841
        (Composite::Percentile(90.0), 778.5, 785.0),
    ] {
        let src = open_composite(&base, op).await;
        assert_eq!(src.item_count(), WIDE_ITEMS);
        let whole = src.read(&WIDE).await.unwrap().into_raster().unwrap();
        let mut holed = 0;
        each_pixel(&whole, |_, x, y, got| {
            let shift = if WIDE_HOLE.contains(&scene_row(y)) {
                holed += 1;
                holed_shift
            } else {
                deep_shift
            };
            close(got, elevation(x, y) + shift, (x, y));
        });
        assert!(holed > 1000, "{op:?} missed the holed rows");

        let seam = WIDE.bbox.max_y - WIDE_HALF as f64 * CELL;
        let halves = [
            (
                0,
                Bbox {
                    min_y: seam,
                    ..WIDE.bbox
                },
            ),
            (
                WIDE_HALF,
                Bbox {
                    max_y: seam,
                    ..WIDE.bbox
                },
            ),
        ];
        let want = whole.bands.band(0).unwrap().to_raster().unwrap();
        let want = want.data();
        for (from, bbox) in halves {
            let part = src
                .read(&WindowReq { bbox, ..WIDE })
                .await
                .unwrap()
                .into_raster()
                .unwrap();
            let band = part.bands.band(0).unwrap().to_raster().unwrap();
            assert_eq!(band.height(), WIDE_HALF);
            let at = from * WIDE_COLS;
            assert_eq!(
                band.data(),
                &want[at..at + WIDE_HALF * WIDE_COLS],
                "{op:?} rows {from}..{}",
                from + WIDE_HALF
            );
        }
    }
}

/// items covering one row band each: `GAP_ITEMS` over the top band,
/// `GAP_ITEMS` over the bottom one, and rows `GAP_TOP..GAP_BOTTOM` covered
/// by nothing. the strips break at both band edges, so one strip reads the
/// top items alone, one the bottom items alone, and the middle one nothing
const GAP_ITEMS: usize = 16;
const GAP_COLS: usize = 1024;
const GAP_ROWS: usize = 300;
const GAP_TOP: usize = 128;
const GAP_BOTTOM: usize = 256;

/// the medians of the two bands' shifts: the even squares up to 30 over the
/// top band, the odd squares up to 31 over the bottom one
const GAP_TOP_MEDIAN: f64 = 226.0;
const GAP_BOTTOM_MEDIAN: f64 = 257.0;

const GAP: WindowReq = WindowReq {
    bbox: Bbox {
        min_x: ORIGIN_X,
        min_y: ORIGIN_Y - GAP_ROWS as f64 * CELL,
        max_x: ORIGIN_X + GAP_COLS as f64 * CELL,
        max_y: ORIGIN_Y,
    },
    resolution: CELL,
    time: None,
};

const GAP_OPEN: [f64; 4] = [
    GAP.bbox.min_x,
    GAP.bbox.min_y,
    GAP.bbox.max_x,
    GAP.bbox.max_y,
];

fn gap_shift(top: bool, i: usize) -> f64 {
    let rank = 2 * i + usize::from(!top);
    (rank * rank) as f64
}

/// `cog` over `rows` rows of the scene from scene row `row0`, so an item
/// can cover a band of the window rather than all of it
fn band_cog(row0: usize, rows: usize, shift: f64) -> Vec<u8> {
    let mut data = Vec::with_capacity(GAP_COLS * rows);
    for row in 0..rows {
        for col in 0..GAP_COLS {
            let lon = ORIGIN_X + col as f64 * CELL + 0.5 * CELL;
            let lat = ORIGIN_Y - (row0 + row) as f64 * CELL - 0.5 * CELL;
            data.push(elevation(lon, lat) + shift);
        }
    }
    let raster = Raster::from_vec(GAP_COLS, rows, data, CELL, f64::NAN).unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(
        &raster,
        &CogParams {
            origin_y: ORIGIN_Y - row0 as f64 * CELL,
            ..params(0)
        },
        &mut buf,
    )
    .unwrap();
    buf.into_inner()
}

fn band_bbox(row0: usize, rows: usize) -> [f64; 4] {
    [
        ORIGIN_X,
        ORIGIN_Y - (row0 + rows) as f64 * CELL,
        ORIGIN_X + GAP_COLS as f64 * CELL,
        ORIGIN_Y - row0 as f64 * CELL,
    ]
}

async fn start_gap_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        let mut features = Vec::new();
        for (band, top, row0, rows) in [
            ("top", true, 0, GAP_TOP),
            ("bottom", false, GAP_BOTTOM, GAP_ROWS - GAP_BOTTOM),
        ] {
            for i in 0..GAP_ITEMS {
                let name = format!("gap_{band}_{i}.tif");
                cogs.insert(name.clone(), band_cog(row0, rows, gap_shift(top, i)));
                features.push(item(
                    &format!("gap_{band}_{i}"),
                    &format!("2024-01-{:02}T00:00:00Z", i + 1),
                    &format!("{base}/cog/{name}"),
                    band_bbox(row0, rows),
                    4326,
                ));
            }
        }
        (cogs, features)
    })
    .await
}

/// a strip reduces the items its own rows touch, which is the stack the
/// whole window has at those rows, and a strip no item reaches comes back
/// nodata rather than reading every item to find out
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_strip_reduces_the_items_over_its_own_rows() {
    const {
        assert!(
            STACK_VALUE_BUDGET / (GAP_COLS * 2 * GAP_ITEMS) == GAP_TOP
                && GAP_BOTTOM == 2 * GAP_TOP
                && GAP_ROWS > GAP_BOTTOM,
            "the strips no longer break at the row bands this test needs"
        )
    };
    let (base, _mock) = start_gap_mock().await;
    let src = open_composite_over(&base, Composite::Median, GAP_OPEN).await;
    assert_eq!(src.item_count(), 2 * GAP_ITEMS);

    let whole = src.read(&GAP).await.unwrap().into_raster().unwrap();
    let (mut top, mut gap, mut bottom) = (0, 0, 0);
    each_pixel(&whole, |_, x, y, got| match scene_row(y) {
        row if row < GAP_TOP => {
            top += 1;
            close(got, elevation(x, y) + GAP_TOP_MEDIAN, (x, y));
        }
        row if row < GAP_BOTTOM => {
            gap += 1;
            assert!(got.is_nan(), "({x:.4},{y:.4}) has {got} over the gap");
        }
        _ => {
            bottom += 1;
            close(got, elevation(x, y) + GAP_BOTTOM_MEDIAN, (x, y));
        }
    });
    assert_eq!(
        (top, gap, bottom),
        (
            GAP_TOP * GAP_COLS,
            (GAP_BOTTOM - GAP_TOP) * GAP_COLS,
            (GAP_ROWS - GAP_BOTTOM) * GAP_COLS
        )
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_percent_outside_the_range_clamps_to_min_and_max() {
    let (base, _mock) = start_mock().await;
    for (percent, want_shift) in [(-10.0, 0.0), (110.0, 1000.0)] {
        let src = open_composite(&base, Composite::Percentile(percent)).await;
        let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
        each_pixel(&chunk, |_, x, y, got| {
            // the hole leaves the old item alone, at +1000 either way
            let shift = if (100..120).contains(&scene_row(y)) {
                1000.0
            } else {
                want_shift
            };
            close(got, elevation(x, y) + shift, (x, y));
        });
    }
}

/// the utm zone pair sentinel-2 straddles at lon 12, the case the anchor
/// crs alone cannot serve
const ZONE_32: u16 = 32632;
const ZONE_33: u16 = 32633;

/// cell of the mixed-crs scene, in metres
const UTM_CELL: f64 = 20.0;

/// top-left corner of the zone 32 anchor item, west of the zone boundary
/// but wide enough to run past it
const MIXED_LON: f64 = 11.9;
const MIXED_LAT: f64 = 47.0;
const MIXED_COLS: usize = 600;
const MIXED_ROWS: usize = 400;

/// cells the zone 33 item reaches past the anchor item's footprint, so a
/// window running off the anchor item still has cover and no test pixel
/// sits within a resampling kernel of the zone 33 item's own edge
const MIXED_MARGIN: usize = 100;

/// marks the zone 33 item's values, so a pixel says which item filled it
const MIXED_SHIFT: f64 = 2000.0;

/// a warped value is one bilinear cell of the scene's curvature away from
/// the scene the cogs were built from
const WARP_TOLERANCE: f64 = 1e-3;

fn to_lonlat(epsg: u16) -> projicio_core::Transform {
    projicio_core::Transform::new(&format!("EPSG:{epsg}"), "EPSG:4326").unwrap()
}

fn from_lonlat(epsg: u16) -> projicio_core::Transform {
    projicio_core::Transform::new("EPSG:4326", &format!("EPSG:{epsg}")).unwrap()
}

/// a utm pixel grid: where its top-left corner sits in its own metres and
/// how many `UTM_CELL` cells it holds
struct UtmGrid {
    epsg: u16,
    origin_x: f64,
    origin_y: f64,
    cols: usize,
    rows: usize,
}

impl UtmGrid {
    /// the grid whose top-left corner is this lon/lat
    fn at(epsg: u16, lon: f64, lat: f64, cols: usize, rows: usize) -> UtmGrid {
        let Coord3d {
            x: origin_x,
            y: origin_y,
            ..
        } = from_lonlat(epsg)
            .convert(Coord3d::new(lon, lat, 0.0))
            .unwrap();
        UtmGrid {
            epsg,
            origin_x,
            origin_y,
            cols,
            rows,
        }
    }

    fn pixel_center(&self, col: usize, row: usize) -> Coord3d {
        Coord3d::new(
            self.origin_x + (col as f64 + 0.5) * UTM_CELL,
            self.origin_y - (row as f64 + 0.5) * UTM_CELL,
            0.0,
        )
    }

    /// corners plus edge midpoints, the boundary points a rotated grid
    /// needs for an honest envelope in another crs
    fn boundary(&self) -> Vec<Coord3d> {
        let xs = [0.0, self.cols as f64 / 2.0, self.cols as f64];
        let ys = [0.0, self.rows as f64 / 2.0, self.rows as f64];
        let mut pts = Vec::with_capacity(9);
        for cols in xs {
            for rows in ys {
                pts.push(Coord3d::new(
                    self.origin_x + cols * UTM_CELL,
                    self.origin_y - rows * UTM_CELL,
                    0.0,
                ));
            }
        }
        pts
    }

    /// the grid's lon/lat footprint, the bbox a stac item declares
    fn footprint(&self) -> [f64; 4] {
        let pts = to_lonlat(self.epsg)
            .convert_batch(&self.boundary())
            .unwrap();
        let mut out = [
            f64::INFINITY,
            f64::INFINITY,
            f64::NEG_INFINITY,
            f64::NEG_INFINITY,
        ];
        for Coord3d { x: lon, y: lat, .. } in pts {
            out = [
                out[0].min(lon),
                out[1].min(lat),
                out[2].max(lon),
                out[3].max(lat),
            ];
        }
        out
    }

    /// the same ground on another crs's axes, plus `margin` cells all
    /// round: the two grids are rotated against each other, so this is
    /// what an item in the neighbouring zone covering the anchor looks like
    fn covering(&self, epsg: u16, margin: usize) -> UtmGrid {
        let to =
            projicio_core::Transform::new(&format!("EPSG:{}", self.epsg), &format!("EPSG:{epsg}"))
                .unwrap();
        let pts = to.convert_batch(&self.boundary()).unwrap();
        let min_x = pts.iter().map(|p| p.x).fold(f64::INFINITY, f64::min);
        let max_x = pts.iter().map(|p| p.x).fold(f64::NEG_INFINITY, f64::max);
        let min_y = pts.iter().map(|p| p.y).fold(f64::INFINITY, f64::min);
        let max_y = pts.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max);
        let margin_m = margin as f64 * UTM_CELL;
        UtmGrid {
            epsg,
            origin_x: min_x - margin_m,
            origin_y: max_y + margin_m,
            cols: ((max_x - min_x) / UTM_CELL).ceil() as usize + 2 * margin,
            rows: ((max_y - min_y) / UTM_CELL).ceil() as usize + 2 * margin,
        }
    }

    /// cog over the shared lon/lat scene on this grid, `shift` marking the
    /// values so tests can tell which item won a pixel, `hole` blanking
    /// rows 100..120 to nodata like `cog`
    fn cog(&self, shift: f64, hole: bool) -> Vec<u8> {
        let mut centers = Vec::with_capacity(self.cols * self.rows);
        for row in 0..self.rows {
            for col in 0..self.cols {
                centers.push(self.pixel_center(col, row));
            }
        }
        let data = to_lonlat(self.epsg)
            .convert_batch(&centers)
            .unwrap()
            .iter()
            .enumerate()
            .map(
                |(i, lonlat)| match hole && (100..120).contains(&(i / self.cols)) {
                    true => f64::NAN,
                    false => elevation(lonlat.x, lonlat.y) + shift,
                },
            )
            .collect();
        let raster = Raster::from_vec(self.cols, self.rows, data, UTM_CELL, f64::NAN).unwrap();
        let params = CogParams {
            geo_keys: GeoKeyDirectory::projected(self.epsg),
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            pixel_width: UTM_CELL,
            pixel_height: UTM_CELL,
            ..params(0)
        };
        let mut buf = std::io::Cursor::new(Vec::new());
        write_cog(&raster, &params, &mut buf).unwrap();
        buf.into_inner()
    }

    /// window over these cells of the grid, aligned to it the way the
    /// engine's chunk windows are
    fn window(&self, col0: usize, row0: usize, cols: usize, rows: usize) -> WindowReq {
        WindowReq {
            bbox: Bbox {
                min_x: self.origin_x + col0 as f64 * UTM_CELL,
                max_x: self.origin_x + (col0 + cols) as f64 * UTM_CELL,
                max_y: self.origin_y - row0 as f64 * UTM_CELL,
                min_y: self.origin_y - (row0 + rows) as f64 * UTM_CELL,
            },
            resolution: UTM_CELL,
            time: None,
        }
    }

    fn row_at(&self, y: f64) -> usize {
        ((self.origin_y - y) / UTM_CELL - 0.5).round() as usize
    }

    fn class_cog(&self, hole: bool) -> Vec<u8> {
        let mut centers = Vec::with_capacity(self.cols * self.rows);
        for row in 0..self.rows {
            for col in 0..self.cols {
                centers.push(self.pixel_center(col, row));
            }
        }
        let data = to_lonlat(self.epsg)
            .convert_batch(&centers)
            .unwrap()
            .iter()
            .enumerate()
            .map(
                |(i, lonlat)| match hole && (100..120).contains(&(i / self.cols)) {
                    true => f64::NAN,
                    false => class_at(lonlat.x, lonlat.y),
                },
            )
            .collect();
        let raster = Raster::from_vec(self.cols, self.rows, data, UTM_CELL, f64::NAN).unwrap();
        let params = CogParams {
            geo_keys: GeoKeyDirectory::projected(self.epsg),
            origin_x: self.origin_x,
            origin_y: self.origin_y,
            pixel_width: UTM_CELL,
            pixel_height: UTM_CELL,
            ..class_params()
        };
        let mut buf = std::io::Cursor::new(Vec::new());
        write_cog(&raster, &params, &mut buf).unwrap();
        buf.into_inner()
    }
}

/// zone 32 and zone 33 items over the same ground: the newest item anchors
/// the grid on zone 32 and holes out rows 100..120, the zone 33 item covers
/// all of it plus a margin, shifted so a warped pixel is recognisable
async fn start_mixed_crs_mock() -> (String, UtmGrid) {
    start_mixed_crs_mock_declaring(|_, _| {}).await
}

async fn start_mixed_crs_mock_declaring(
    declare: impl Fn(&mut serde_json::Value, u16),
) -> (String, UtmGrid) {
    let anchor = UtmGrid::at(ZONE_32, MIXED_LON, MIXED_LAT, MIXED_COLS, MIXED_ROWS);
    let other = anchor.covering(ZONE_33, MIXED_MARGIN);
    let (base, _mock) = start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("zone32.tif".into(), anchor.cog(0.0, true));
        cogs.insert("zone33.tif".into(), other.cog(MIXED_SHIFT, false));
        let mut features = vec![
            item(
                "zone32",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/zone32.tif"),
                anchor.footprint(),
                u32::from(ZONE_32),
            ),
            item(
                "zone33",
                "2020-01-01T00:00:00Z",
                &format!("{base}/cog/zone33.tif"),
                other.footprint(),
                u32::from(ZONE_33),
            ),
        ];
        declare(&mut features[0], ZONE_32);
        declare(&mut features[1], ZONE_33);
        (cogs, features)
    })
    .await;
    (base, anchor)
}

/// covers both footprints, so the open search finds the whole scene
const MIXED_SEARCH_BBOX: [f64; 4] = [11.8, 46.85, 12.15, 47.05];

async fn open_mixed(base: &str) -> StacSrc {
    let search = StacSearch::new(base, "test-s2", "data", MIXED_SEARCH_BBOX);
    tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap()
}

fn close_warped(got: f64, want: f64, at: (f64, f64)) {
    assert!(
        (got - want).abs() < WARP_TOLERANCE,
        "({:.1},{:.1}): {got} vs {want}",
        at.0,
        at.1
    );
}

/// an item on another crs is kept and warped onto the anchor grid, so it
/// fills the anchor-crs item's nodata rows instead of leaving them empty
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_item_in_another_crs_fills_the_anchor_items_nodata() {
    let (base, anchor) = start_mixed_crs_mock().await;
    let src = open_mixed(&base).await;
    assert_eq!(src.item_count(), 2, "the zone 33 item was dropped");
    assert_eq!(*src.crs(), Crs::from_epsg(u32::from(ZONE_32)).unwrap());
    assert_the_zone_33_item_fills_the_holed_rows(&src, &anchor).await;
}

async fn assert_the_zone_33_item_fills_the_holed_rows(src: &StacSrc, anchor: &UtmGrid) {
    // a hundred cells square over the holed rows, well inside both items
    let req = anchor.window(100, 50, 100, 100);
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let lonlat = to_lonlat(ZONE_32);
    let (mut plain, mut holed) = (0, 0);
    each_pixel(&chunk, |_, x, y, got| {
        let Coord3d { x: lon, y: lat, .. } = lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
        let in_hole = (100..120).contains(&anchor.row_at(y));
        match in_hole {
            true => holed += 1,
            false => plain += 1,
        }
        let shift = if in_hole { MIXED_SHIFT } else { 0.0 };
        close_warped(got, elevation(lon, lat) + shift, (x, y));
    });
    assert_eq!((plain, holed), (8000, 2000), "window missed a case");
}

fn utm_without_its_code(zone: u16) -> projicio_core::iso19111::Crs {
    let mut crs = create_coordinate_reference_system(u32::from(zone)).unwrap();
    let projicio_core::iso19111::Crs::Projected(projected) = &mut crs else {
        panic!("EPSG:{zone} is projected");
    };
    projected.identifiers.clear();
    projected.name = format!("UTM {zone} renamed");
    crs
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn items_without_a_code_read_their_crs_from_proj_wkt2_and_proj_projjson() {
    let (base, anchor) = start_mixed_crs_mock_declaring(|f, zone| {
        without_projection_fields(f);
        let codeless = utm_without_its_code(zone);
        match zone {
            ZONE_32 => {
                f["properties"]["proj:wkt2"] = codeless
                    .to_wkt(WktDialect::Wkt2_2019, WktLayout::SingleLine)
                    .unwrap()
                    .into();
            }
            _ => {
                f["assets"]["data"]["proj:projjson"] =
                    serde_json::from_str(&codeless.to_projjson()).unwrap();
            }
        }
    })
    .await;
    let src = open_mixed(&base).await;
    assert_eq!(src.item_count(), 2, "the zone 33 item was dropped");
    assert_eq!(src.crs().epsg(), None);
    let anchor_crs = src.crs().projicio().unwrap();
    assert!(
        anchor_crs.is_equivalent_to(&utm_without_its_code(ZONE_32), Criterion::Equivalent),
        "{anchor_crs:?}"
    );
    assert_the_zone_33_item_fills_the_holed_rows(&src, &anchor).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_asset_proj_code_overrides_the_item_properties() {
    let (base, anchor) = start_mixed_crs_mock_declaring(|f, zone| {
        without_projection_fields(f);
        f["properties"]["proj:code"] = format!("EPSG:{ZONE_32}").into();
        f["assets"]["data"]["proj:code"] = format!("EPSG:{zone}").into();
    })
    .await;
    let src = open_mixed(&base).await;
    assert_eq!(src.item_count(), 2, "the zone 33 item was dropped");
    assert_eq!(*src.crs(), Crs::from_epsg(u32::from(ZONE_32)).unwrap());
    assert_the_zone_33_item_fills_the_holed_rows(&src, &anchor).await;
}

/// a window straddling the two items' coverage composites both: the zone
/// 32 item wins its own half, the zone 33 item covers the ground past the
/// zone 32 item's east edge
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_straddling_two_crss_composites_both() {
    let (base, anchor) = start_mixed_crs_mock().await;
    let src = open_mixed(&base).await;

    // fifty cells either side of the zone 32 item's east edge, clear of
    // its holed rows
    let req = anchor.window(MIXED_COLS - 50, 150, 100, 100);
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let east_edge = anchor.origin_x + MIXED_COLS as f64 * UTM_CELL;
    let lonlat = to_lonlat(ZONE_32);
    let (mut zone32, mut zone33) = (0, 0);
    each_pixel(&chunk, |_, x, y, got| {
        let Coord3d { x: lon, y: lat, .. } = lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
        let shift = match x < east_edge {
            true => {
                zone32 += 1;
                0.0
            }
            false => {
                zone33 += 1;
                MIXED_SHIFT
            }
        };
        close_warped(got, elevation(lon, lat) + shift, (x, y));
    });
    assert_eq!((zone32, zone33), (5000, 5000), "window missed a case");
}

/// the easting two opposite corners of a lon/lat footprint reach in the
/// anchor crs, the way item footprints once converted
fn two_corner_max_x(footprint: [f64; 4]) -> f64 {
    let to_native = from_lonlat(ZONE_32);
    let Coord3d { x: west, .. } = to_native
        .convert(Coord3d::new(footprint[0], footprint[1], 0.0))
        .unwrap();
    let Coord3d { x: east, .. } = to_native
        .convert(Coord3d::new(footprint[2], footprint[3], 0.0))
        .unwrap();
    west.max(east)
}

/// the zone 33 item's footprint comes out rotated in the anchor crs, so
/// its far corner reaches east of what two opposite corners of its
/// lon/lat bbox convert to. a window on that ground is covered by the
/// item and used to be skipped for it, coming back empty
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_past_the_two_corner_footprint_still_finds_the_item() {
    let (base, anchor) = start_mixed_crs_mock().await;
    let src = open_mixed(&base).await;

    let other = anchor.covering(ZONE_33, MIXED_MARGIN);
    let first_col = (two_corner_max_x(other.footprint()) - anchor.origin_x) / UTM_CELL;
    // the first anchor column past that easting, over rows where the
    // item's rotated corner still has six cells of cover to spare
    let req = anchor.window(first_col.ceil() as usize, 373, 10, 64);
    assert!(
        req.bbox.min_x > anchor.origin_x + MIXED_COLS as f64 * UTM_CELL,
        "the window is not clear of the zone 32 item"
    );

    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let lonlat = to_lonlat(ZONE_32);
    let mut seen = 0;
    each_pixel(&chunk, |_, x, y, got| {
        let Coord3d { x: lon, y: lat, .. } = lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
        seen += 1;
        close_warped(got, elevation(lon, lat) + MIXED_SHIFT, (x, y));
    });
    assert_eq!(seen, 10 * 64);
}

/// the two-degree search block boundary the tilted window reaches over
const BLOCK_EDGE_LAT: f64 = 46.0;

/// the window reaching over it: wide enough that the anchor grid's
/// rotation against lon/lat carries its south-east corner past the
/// boundary, tall enough that both corners the conversion once used stay
/// north of it
const BLOCK_EDGE_COLS: usize = 1800;
const BLOCK_EDGE_ROWS: usize = 70;

/// the anchor item sits this many cells north of the window, far enough
/// that its own envelope does not reach it: the window's only cover is
/// the item past the boundary
const BLOCK_EDGE_ANCHOR_ROWS: usize = 40;
const BLOCK_EDGE_GAP_ROWS: usize = 150;

/// the zone 33 item covering the corner past the boundary, and how far
/// south of the boundary its northernmost corner sits, so its whole
/// footprint falls in the block past it
const BLOCK_EDGE_COVER_COLS: usize = 800;
const BLOCK_EDGE_COVER_ROWS: usize = 100;
const BLOCK_EDGE_COVER_CLEARANCE: f64 = 0.002;

/// cells of the cover item a checked pixel keeps clear of its edge, past
/// which a warped sample falls back to the nearest cell it has
const BLOCK_EDGE_INSET: f64 = 2.0;

/// pixels of the window the cover item reaches once that inset is taken
/// off, well under the near three thousand it actually fills
const BLOCK_EDGE_MIN_COVERED: usize = 1000;

/// the anchor grid whose south-east corner tilts past `BLOCK_EDGE_LAT`:
/// the window's south edge crosses the boundary at its midpoint, leaving
/// half the tilt on either side
fn block_edge_anchor() -> UtmGrid {
    let Coord3d { x, y, .. } = from_lonlat(ZONE_32)
        .convert(Coord3d::new(MIXED_LON, BLOCK_EDGE_LAT, 0.0))
        .unwrap();
    let to_south_edge = BLOCK_EDGE_ANCHOR_ROWS + BLOCK_EDGE_GAP_ROWS + BLOCK_EDGE_ROWS;
    UtmGrid {
        epsg: ZONE_32,
        origin_x: x - BLOCK_EDGE_COLS as f64 / 2.0 * UTM_CELL,
        origin_y: y + to_south_edge as f64 * UTM_CELL,
        cols: BLOCK_EDGE_COLS,
        rows: BLOCK_EDGE_ANCHOR_ROWS,
    }
}

/// the zone 33 item covering the window's corner past the boundary. its
/// north edge climbs eastward where the window's south edge falls, so
/// they cross and leave a wedge of shared ground
fn block_edge_cover(req: &WindowReq) -> UtmGrid {
    let Coord3d { x: lon, .. } = to_lonlat(ZONE_32)
        .convert(Coord3d::new(req.bbox.max_x, req.bbox.min_y, 0.0))
        .unwrap();
    let Coord3d { x, y, .. } = from_lonlat(ZONE_33)
        .convert(Coord3d::new(
            lon,
            BLOCK_EDGE_LAT - BLOCK_EDGE_COVER_CLEARANCE,
            0.0,
        ))
        .unwrap();
    UtmGrid {
        epsg: ZONE_33,
        origin_x: x - BLOCK_EDGE_COVER_COLS as f64 * UTM_CELL,
        origin_y: y,
        cols: BLOCK_EDGE_COVER_COLS,
        rows: BLOCK_EDGE_COVER_ROWS,
    }
}

/// a window on the anchor grid is rotated against lon/lat too, so its
/// south-east corner sits in a search block that two opposite corners of
/// its bbox never name. the item covering that corner lives only in that
/// block, and used to be searched for only where the window was not
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_window_tilted_past_a_block_boundary_searches_that_block() {
    let anchor = block_edge_anchor();
    let req = anchor.window(
        0,
        BLOCK_EDGE_ANCHOR_ROWS + BLOCK_EDGE_GAP_ROWS,
        BLOCK_EDGE_COLS,
        BLOCK_EDGE_ROWS,
    );
    let cover = block_edge_cover(&req);

    let corners = to_lonlat(ZONE_32)
        .convert_batch(&[
            Coord3d::new(req.bbox.min_x, req.bbox.min_y, 0.0),
            Coord3d::new(req.bbox.max_x, req.bbox.max_y, 0.0),
            Coord3d::new(req.bbox.max_x, req.bbox.min_y, 0.0),
        ])
        .unwrap();
    let two_corner_min_lat = corners[0].y.min(corners[1].y);
    assert!(
        corners[2].y < BLOCK_EDGE_LAT && two_corner_min_lat > BLOCK_EDGE_LAT,
        "the window does not straddle the boundary the way the case needs: \
         corner {}, two-corner {two_corner_min_lat}",
        corners[2].y
    );
    assert!(
        cover.footprint()[3] < BLOCK_EDGE_LAT && anchor.footprint()[1] > BLOCK_EDGE_LAT,
        "the two items do not sit on opposite sides of the boundary"
    );

    let (base, _mock) = start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("edge_anchor.tif".into(), anchor.cog(0.0, false));
        cogs.insert("edge_cover.tif".into(), cover.cog(MIXED_SHIFT, false));
        let features = vec![
            item(
                "edge_anchor",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/edge_anchor.tif"),
                anchor.footprint(),
                u32::from(ZONE_32),
            ),
            item(
                "edge_cover",
                "2020-01-01T00:00:00Z",
                &format!("{base}/cog/edge_cover.tif"),
                cover.footprint(),
                u32::from(ZONE_33),
            ),
        ];
        (cogs, features)
    })
    .await;

    // the open search covers the anchor item alone, so the cover item can
    // only arrive through the block search the window drives
    let search = StacSearch::new(&base, "test-s2", "data", anchor.footprint());
    let src = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(
        src.item_count(),
        1,
        "the open search reached the cover item"
    );

    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!(
        src.item_count(),
        2,
        "the block past the boundary was never searched"
    );

    let lonlat = to_lonlat(ZONE_32);
    let to_cover = projicio_core::Transform::new("EPSG:32632", "EPSG:32633").unwrap();
    let mut covered = 0;
    each_pixel(&chunk, |_, x, y, got| {
        let Coord3d { x: cx, y: cy, .. } = to_cover.convert(Coord3d::new(x, y, 0.0)).unwrap();
        let col = (cx - cover.origin_x) / UTM_CELL;
        let row = (cover.origin_y - cy) / UTM_CELL;
        let inside = col > BLOCK_EDGE_INSET
            && row > BLOCK_EDGE_INSET
            && col < cover.cols as f64 - BLOCK_EDGE_INSET
            && row < cover.rows as f64 - BLOCK_EDGE_INSET;
        if !inside {
            return;
        }
        let Coord3d { x: lon, y: lat, .. } = lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
        covered += 1;
        close_warped(got, elevation(lon, lat) + MIXED_SHIFT, (x, y));
    });
    assert!(
        covered > BLOCK_EDGE_MIN_COVERED,
        "only {covered} window pixels came back from the cover item"
    );
}

/// the engine splits a pull into chunks, so a mixed-crs item is read once
/// per chunk with its own planned window. those reads must land on the
/// same item pixels the one-shot read of the whole window lands on
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn chunked_pull_equals_the_whole_window_across_crss() {
    let (base, anchor) = start_mixed_crs_mock().await;
    // two chunks wide at the source's 256 px chunking, taking in the holed
    // rows the zone 33 item fills
    let req = anchor.window(0, 0, 512, 256);

    let whole = open_mixed(&base)
        .await
        .read(&req)
        .await
        .unwrap()
        .into_raster()
        .unwrap();

    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(open_mixed(&base).await));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let chunked = engine.pull(node, req).await.unwrap().into_raster().unwrap();
    assert_eq!(chunked.bbox, whole.bbox);

    let lonlat = to_lonlat(ZONE_32);
    let mut holed = 0;
    each_pixel(&chunked, |_, x, y, got| {
        let Coord3d { x: lon, y: lat, .. } = lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
        let in_hole = (100..120).contains(&anchor.row_at(y));
        holed += usize::from(in_hole);
        let shift = if in_hole { MIXED_SHIFT } else { 0.0 };
        close_warped(got, elevation(lon, lat) + shift, (x, y));
    });
    assert_eq!(holed, 20 * 512, "the pull missed the holed rows");

    let one = whole.bands.band(0).unwrap().to_raster().unwrap();
    let one = one.data();
    let many = chunked.bands.band(0).unwrap().to_raster().unwrap();
    let many = many.data();
    assert_eq!(one.len(), many.len());
    for (i, (a, b)) in one.iter().zip(many).enumerate() {
        assert!(
            (a - b).abs() < 1e-9,
            "pixel {i}: whole {a} vs chunked {b}, the two plans disagree"
        );
    }
}

/// the same zone pair with one cog per band, the sentinel-2 layout: both
/// assets of the zone 33 item are warped, so a window past the zone 32
/// item comes back with the bands still in asset order
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn per_asset_cogs_of_an_item_in_another_crs_stay_in_order() {
    let anchor = UtmGrid::at(ZONE_32, MIXED_LON, MIXED_LAT, MIXED_COLS, MIXED_ROWS);
    let other = anchor.covering(ZONE_33, MIXED_MARGIN);
    let (base, _mock) = start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("z32_red.tif".into(), anchor.cog(0.0, false));
        cogs.insert("z32_nir.tif".into(), anchor.cog(NIR_SHIFT, false));
        cogs.insert("z33_red.tif".into(), other.cog(MIXED_SHIFT, false));
        cogs.insert(
            "z33_nir.tif".into(),
            other.cog(NIR_SHIFT + MIXED_SHIFT, false),
        );
        let features = vec![
            asset_item(
                "z32",
                "2024-06-01T00:00:00Z",
                &[
                    ("red", format!("{base}/cog/z32_red.tif")),
                    ("nir", format!("{base}/cog/z32_nir.tif")),
                ],
                anchor.footprint(),
                u32::from(ZONE_32),
            ),
            asset_item(
                "z33",
                "2020-01-01T00:00:00Z",
                &[
                    ("red", format!("{base}/cog/z33_red.tif")),
                    ("nir", format!("{base}/cog/z33_nir.tif")),
                ],
                other.footprint(),
                u32::from(ZONE_33),
            ),
        ];
        (cogs, features)
    })
    .await;

    let mut search = StacSearch::new(&base, "test-s2", "red", MIXED_SEARCH_BBOX);
    search.assets = vec!["red".into(), "nir".into()];
    let src = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(src.item_count(), 2);
    assert_eq!(src.bands(), 2);

    // fifty cells past the zone 32 item, where only the warped item covers
    let req = anchor.window(MIXED_COLS, 150, 50, 50);
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), 2);
    let lonlat = to_lonlat(ZONE_32);
    let mut seen = 0;
    each_pixel(&chunk, |bi, x, y, got| {
        let Coord3d { x: lon, y: lat, .. } = lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
        let nir = if bi == 0 { 0.0 } else { NIR_SHIFT };
        seen += 1;
        close_warped(got, elevation(lon, lat) + MIXED_SHIFT + nir, (x, y));
    });
    assert_eq!(seen, 2 * 50 * 50);
}

fn population_std_dev(values: &[f64]) -> f64 {
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    (values.iter().map(|v| (v - mean) * (v - mean)).sum::<f64>() / values.len() as f64).sqrt()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn std_dev_is_the_population_spread_of_the_stack() {
    // two shifts 900 apart spread 450 either side of their mean, which pins
    // the divisor at n rather than n-1
    assert_eq!(population_std_dev(&[100.0, 1000.0]), 450.0);

    let (base, _mock) = start_composite_mock().await;
    let src = open_composite(&base, Composite::StdDev).await;
    let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
    let (mut three_deep, mut two_deep) = (0, 0);
    each_pixel(&chunk, |_, x, y, got| {
        // the elevation is common to every item, so only the shifts spread
        if (100..120).contains(&scene_row(y)) {
            two_deep += 1;
            close(got, population_std_dev(&[100.0, 1000.0]), (x, y));
        } else {
            three_deep += 1;
            close(got, population_std_dev(&[0.0, 100.0, 1000.0]), (x, y));
        }
    });
    assert!(three_deep > 1000 && two_deep > 1000, "window missed a case");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn count_reports_how_many_items_had_a_value() {
    let (base, _mock) = start_mock().await;
    let src = open_composite(&base, Composite::Count).await;
    let chunk = src.read(&OVERLAP).await.unwrap().into_raster().unwrap();
    let (mut both, mut old_only) = (0, 0);
    each_pixel(&chunk, |_, _, y, got| {
        // left and old both cover this window, left holing out rows 100..120
        if (100..120).contains(&scene_row(y)) {
            old_only += 1;
            assert_eq!(got, 1.0);
        } else {
            both += 1;
            assert_eq!(got, 2.0);
        }
    });
    assert!(both > 1000 && old_only > 1000, "window missed a case");

    // past the east edge of every item nothing is counted, the pixel is
    // nodata rather than zero
    let req = WindowReq {
        bbox: Bbox {
            min_x: 7.5,
            max_x: 7.7,
            ..OVERLAP.bbox
        },
        ..OVERLAP
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let mut bare = 0;
    each_pixel(&chunk, |_, x, _, got| {
        if x < 7.6 {
            assert_eq!(got, 2.0);
        } else {
            bare += 1;
            assert!(got.is_nan(), "({x:.4}) past every item: {got}");
        }
    });
    assert!(bare > 1000, "window missed the uncovered half");
}

const CLASS_CODES: [f64; 4] = [10.0, 20.0, 30.0, 80.0];

fn class_at(lon: f64, lat: f64) -> f64 {
    let stripe = (lon * 300.0).floor() as i64 + (lat * 200.0).floor() as i64;
    CLASS_CODES[stripe.rem_euclid(CLASS_CODES.len() as i64) as usize]
}

fn class_params() -> CogParams {
    CogParams {
        // terrano averages the overviews it writes
        overview_levels: 0,
        ..params(0)
    }
}

fn class_off_codes(chunk: &RasterChunk) -> Vec<f64> {
    chunk
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .iter()
        .copied()
        .filter(|v| !v.is_nan() && !CLASS_CODES.contains(v))
        .collect()
}

const CLASS_COLS: usize = 200;
const CLASS_ROWS: usize = 200;
const CLASS_BBOX: [f64; 4] = [
    ORIGIN_X,
    ORIGIN_Y - CLASS_ROWS as f64 * CELL,
    ORIGIN_X + CLASS_COLS as f64 * CELL,
    ORIGIN_Y,
];

async fn start_class_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut data = Vec::with_capacity(CLASS_COLS * CLASS_ROWS);
        for row in 0..CLASS_ROWS {
            for col in 0..CLASS_COLS {
                let lon = ORIGIN_X + (col as f64 + 0.5) * CELL;
                let lat = ORIGIN_Y - (row as f64 + 0.5) * CELL;
                data.push(class_at(lon, lat));
            }
        }
        let raster = Raster::from_vec(CLASS_COLS, CLASS_ROWS, data, CELL, f64::NAN).unwrap();
        let mut buf = std::io::Cursor::new(Vec::new());
        write_cog(&raster, &class_params(), &mut buf).unwrap();
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("classes.tif".into(), buf.into_inner());
        let features = vec![item(
            "classes",
            "2024-06-01T00:00:00Z",
            &format!("{base}/cog/classes.tif"),
            CLASS_BBOX,
            4326,
        )];
        (cogs, features)
    })
    .await
}

fn class_search(
    base: &str,
    bbox: [f64; 4],
    value_kind: ValueKind,
    composite: Composite,
) -> StacSearch {
    let mut search = StacSearch::new(base, "landcover", "data", bbox);
    search.value_kinds = BTreeMap::from([("data".to_string(), value_kind)]);
    search.composite = composite;
    search
}

async fn open_search(search: StacSearch) -> StacSrc {
    tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_categorical_search_decimates_its_items_by_mode() {
    let (base, _mock) = start_class_mock().await;
    let req = WindowReq {
        bbox: Bbox::new(CLASS_BBOX[0], CLASS_BBOX[1], CLASS_BBOX[2], CLASS_BBOX[3]),
        resolution: 4.0 * CELL,
        time: None,
    };
    let read = |value_kind| {
        let base = base.clone();
        async move {
            let search = class_search(&base, CLASS_BBOX, value_kind, Composite::Latest);
            let src = open_search(search).await;
            src.read(&req).await.unwrap().into_raster().unwrap()
        }
    };

    let categorical = read(ValueKind::Categorical).await;
    assert_eq!(class_off_codes(&categorical), Vec::<f64>::new());
    assert!(
        categorical
            .bands
            .band(0)
            .unwrap()
            .to_raster()
            .unwrap()
            .data()
            .iter()
            .all(|v| !v.is_nan()),
        "the item did not cover the window"
    );

    let continuous = read(ValueKind::Continuous).await;
    assert!(
        !class_off_codes(&continuous).is_empty(),
        "no block of the fixture mixes codes"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_categorical_item_in_another_crs_warps_to_class_codes() {
    let anchor = UtmGrid::at(ZONE_32, MIXED_LON, MIXED_LAT, MIXED_COLS, MIXED_ROWS);
    let other = anchor.covering(ZONE_33, MIXED_MARGIN);
    let (base, _mock) = start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("class32.tif".into(), anchor.class_cog(true));
        cogs.insert("class33.tif".into(), other.class_cog(false));
        let features = vec![
            item(
                "class32",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/class32.tif"),
                anchor.footprint(),
                u32::from(ZONE_32),
            ),
            item(
                "class33",
                "2020-01-01T00:00:00Z",
                &format!("{base}/cog/class33.tif"),
                other.footprint(),
                u32::from(ZONE_33),
            ),
        ];
        (cogs, features)
    })
    .await;
    // the anchor's holed rows 100..120 are rows 50..70 of this window
    let req = anchor.window(100, 50, 100, 100);
    let read = |value_kind| {
        let base = base.clone();
        async move {
            let search = class_search(&base, MIXED_SEARCH_BBOX, value_kind, Composite::Latest);
            let src = open_search(search).await;
            assert_eq!(src.item_count(), 2, "the zone 33 item was dropped");
            src.read(&req).await.unwrap().into_raster().unwrap()
        }
    };

    let categorical = read(ValueKind::Categorical).await;
    assert_eq!(class_off_codes(&categorical), Vec::<f64>::new());
    let warped = categorical.bands.band(0).unwrap().to_raster().unwrap();
    let warped = &warped.data()[50 * 100..70 * 100];
    assert!(
        warped.iter().all(|v| !v.is_nan()),
        "the zone 33 item did not fill the anchor's hole"
    );

    let continuous = read(ValueKind::Continuous).await;
    assert!(
        !class_off_codes(&continuous).is_empty(),
        "the warp blends no codes"
    );
}

#[test]
fn a_categorical_search_refuses_the_composites_that_blend_values() {
    for (composite, name) in [
        (Composite::Mean, "mean"),
        (Composite::Median, "median"),
        (Composite::Percentile(90.0), "percentile"),
        (Composite::StdDev, "stddev"),
        (
            Composite::GapFill {
                longest_gap_days: 30,
                days_band: true,
            },
            "gapfill",
        ),
    ] {
        let search = class_search(
            "http://127.0.0.1:9",
            CLASS_BBOX,
            ValueKind::Categorical,
            composite,
        );
        let Err(err) = StacSrc::open(&search) else {
            panic!("a categorical {name} search opened");
        };
        assert!(err.to_string().contains(name), "{err}");
    }
}

#[test]
fn composites_keep_refuse_or_replace_the_value_kind() {
    use ValueKind::{Categorical, Continuous};
    for composite in [Composite::Latest, Composite::Min, Composite::Max] {
        assert_eq!(composite.output_value_kind(Categorical), Some(Categorical));
        assert_eq!(composite.output_value_kind(Continuous), Some(Continuous));
    }
    for composite in [
        Composite::Mean,
        Composite::Median,
        Composite::Percentile(90.0),
        Composite::StdDev,
    ] {
        assert_eq!(composite.output_value_kind(Categorical), None);
        assert_eq!(composite.output_value_kind(Continuous), Some(Continuous));
    }
    assert_eq!(
        Composite::Count.output_value_kind(Categorical),
        Some(Continuous)
    );
    assert_eq!(
        Composite::Count.output_value_kind(Continuous),
        Some(Continuous)
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_categorical_search_negotiates_its_composites_kind() {
    let (base, _mock) = start_class_mock().await;
    for (composite, expected) in [
        (Composite::Latest, ValueKind::Categorical),
        (Composite::Min, ValueKind::Categorical),
        (Composite::Max, ValueKind::Categorical),
        (Composite::Count, ValueKind::Continuous),
    ] {
        let search = class_search(&base, CLASS_BBOX, ValueKind::Categorical, composite);
        let mut g = Graph::new();
        let node = g.add_source(Box::new(open_search(search).await));
        let engine = Engine::new(g, 64 << 20).unwrap();
        assert_eq!(
            engine.caps(node).raster().value_kinds,
            BandKinds::from(expected),
            "{composite:?}"
        );
    }
}

async fn start_elevation_and_class_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let mut elevations = Vec::with_capacity(CLASS_COLS * CLASS_ROWS);
        let mut classes = Vec::with_capacity(CLASS_COLS * CLASS_ROWS);
        for row in 0..CLASS_ROWS {
            for col in 0..CLASS_COLS {
                let lon = ORIGIN_X + (col as f64 + 0.5) * CELL;
                let lat = ORIGIN_Y - (row as f64 + 0.5) * CELL;
                elevations.push(elevation(lon, lat));
                classes.push(class_at(lon, lat));
            }
        }
        let encode = |data: Vec<f64>| -> Vec<u8> {
            let raster = Raster::from_vec(CLASS_COLS, CLASS_ROWS, data, CELL, f64::NAN).unwrap();
            let mut buf = std::io::Cursor::new(Vec::new());
            write_cog(&raster, &class_params(), &mut buf).unwrap();
            buf.into_inner()
        };
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("elevation.tif".into(), encode(elevations));
        cogs.insert("classes.tif".into(), encode(classes));
        let features = vec![asset_item(
            "pair",
            "2024-06-01T00:00:00Z",
            &[
                ("data", format!("{base}/cog/elevation.tif")),
                ("classes", format!("{base}/cog/classes.tif")),
            ],
            CLASS_BBOX,
            4326,
        )];
        (cogs, features)
    })
    .await
}

fn bits(values: &[f64]) -> Vec<u64> {
    values.iter().map(|v| v.to_bits()).collect()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_reads_each_asset_by_its_own_kind() {
    let (base, _mock) = start_elevation_and_class_mock().await;
    let req = WindowReq {
        bbox: Bbox::new(CLASS_BBOX[0], CLASS_BBOX[1], CLASS_BBOX[2], CLASS_BBOX[3]),
        resolution: 4.0 * CELL,
        time: None,
    };
    let read = |assets: &[&str], categorical: &[&str]| {
        let mut search = StacSearch::new(&base, "landcover", assets[0], CLASS_BBOX);
        search.assets = assets.iter().map(|asset| asset.to_string()).collect();
        search.value_kinds = categorical
            .iter()
            .map(|asset| (asset.to_string(), ValueKind::Categorical))
            .collect();
        async move {
            let mut g = Graph::new();
            let node = g.add_source(Box::new(open_search(search).await));
            let engine = Engine::new(g, 64 << 20).unwrap();
            let kinds = engine.caps(node).raster().value_kinds.clone();
            let chunk = engine.pull(node, req).await.unwrap().into_raster().unwrap();
            (kinds, chunk)
        }
    };
    let band = |chunk: &RasterChunk, index: usize| {
        chunk
            .bands
            .band(index)
            .unwrap()
            .to_raster()
            .unwrap()
            .data()
            .to_vec()
    };
    let off_codes = |values: Vec<f64>| -> Vec<f64> {
        values
            .into_iter()
            .filter(|v| !v.is_nan() && !CLASS_CODES.contains(v))
            .collect()
    };

    let (kinds, mixed) = read(&["data", "classes"], &["classes"]).await;
    assert_eq!(
        kinds,
        BandKinds::from_bands(vec![ValueKind::Continuous, ValueKind::Categorical])
    );
    assert_eq!(off_codes(band(&mixed, 1)), Vec::<f64>::new());
    assert!(
        band(&mixed, 1).iter().all(|v| !v.is_nan()),
        "the item did not cover the window"
    );
    let (_, reference) = read(&["data"], &[]).await;
    assert_eq!(bits(&band(&mixed, 0)), bits(&band(&reference, 0)));

    let (_, every_asset_continuous) = read(&["data", "classes"], &[]).await;
    assert!(
        !off_codes(band(&every_asset_continuous, 1)).is_empty(),
        "no block of the fixture mixes codes"
    );
    let (_, every_asset_categorical) = read(&["data", "classes"], &["data", "classes"]).await;
    assert_ne!(
        bits(&band(&every_asset_categorical, 0)),
        bits(&band(&reference, 0))
    );
}

#[test]
fn a_value_kind_for_no_asset_or_a_blended_categorical_asset_fails() {
    let mut search = StacSearch::new("http://127.0.0.1:9", "s2", "red", CLASS_BBOX);
    search.assets = vec!["red".into(), "scl".into()];
    search.value_kinds = BTreeMap::from([("qa".to_string(), ValueKind::Categorical)]);
    let err = search
        .asset_value_kinds()
        .expect_err("a kind for no asset passed");
    assert!(err.to_string().contains("qa"), "{err}");

    search.value_kinds = BTreeMap::from([("scl".to_string(), ValueKind::Categorical)]);
    assert_eq!(
        search.asset_value_kinds().unwrap(),
        [ValueKind::Continuous, ValueKind::Categorical]
    );
    search.composite = Composite::Median;
    let err = search
        .asset_value_kinds()
        .expect_err("a median over a categorical asset passed");
    assert!(
        err.to_string().contains("median") && err.to_string().contains("scl"),
        "{err}"
    );
}

const COARSE_CELL: f64 = 2.0 * CELL;

// a quarter cell keeps every pixel centre of a one, two or four cell pull off a coarse pixel edge
const OFF_GRID: f64 = 0.25 * CELL;

fn coarse_code(col: usize, row: usize) -> f64 {
    // a four cell block is two by two coarse pixels, which share one code here
    CLASS_CODES[(col / 2 + 3 * (row / 2)) % CLASS_CODES.len()]
}

fn grid_cog(
    params: &CogParams,
    cols: usize,
    rows: usize,
    value: impl Fn(usize, usize) -> f64,
) -> Vec<u8> {
    let mut data = Vec::with_capacity(cols * rows);
    for row in 0..rows {
        for col in 0..cols {
            data.push(value(col, row));
        }
    }
    let raster = Raster::from_vec(cols, rows, data, params.pixel_width, f64::NAN).unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(&raster, params, &mut buf).unwrap();
    buf.into_inner()
}

// bilinear sampling reproduces a linear field exactly, so any offset in the read shows as a value error
fn ramp(lon: f64, lat: f64) -> f64 {
    (lon - ORIGIN_X) / CELL + 1000.0 * (ORIGIN_Y - lat) / CELL
}

async fn start_mixed_resolution_mock() -> (String, Arc<Mock>) {
    start_mock_with(|base| {
        let coarse = |origin_x: f64, origin_y: f64| CogParams {
            origin_x,
            origin_y,
            pixel_width: COARSE_CELL,
            pixel_height: COARSE_CELL,
            ..class_params()
        };
        let (coarse_cols, coarse_rows) = (CLASS_COLS / 2, CLASS_ROWS / 2);
        let mut cogs = std::collections::HashMap::new();
        cogs.insert(
            "red.tif".into(),
            grid_cog(&class_params(), CLASS_COLS, CLASS_ROWS, |col, row| {
                elevation(
                    ORIGIN_X + (col as f64 + 0.5) * CELL,
                    ORIGIN_Y - (row as f64 + 0.5) * CELL,
                )
            }),
        );
        cogs.insert(
            "scl.tif".into(),
            grid_cog(
                &coarse(ORIGIN_X, ORIGIN_Y),
                coarse_cols,
                coarse_rows,
                coarse_code,
            ),
        );
        cogs.insert(
            "scl_off_grid.tif".into(),
            grid_cog(
                &coarse(ORIGIN_X + OFF_GRID, ORIGIN_Y - OFF_GRID),
                coarse_cols,
                coarse_rows,
                coarse_code,
            ),
        );
        let ramp_off_grid = CogParams {
            origin_x: ORIGIN_X + OFF_GRID,
            origin_y: ORIGIN_Y - OFF_GRID,
            ..class_params()
        };
        cogs.insert(
            "ramp_off_grid.tif".into(),
            grid_cog(&ramp_off_grid, CLASS_COLS, CLASS_ROWS, |col, row| {
                ramp(
                    ramp_off_grid.origin_x + (col as f64 + 0.5) * CELL,
                    ramp_off_grid.origin_y - (row as f64 + 0.5) * CELL,
                )
            }),
        );
        let features = vec![asset_item(
            "mixed",
            "2024-06-01T00:00:00Z",
            &[
                ("red", format!("{base}/cog/red.tif")),
                ("scl", format!("{base}/cog/scl.tif")),
                ("scl_off_grid", format!("{base}/cog/scl_off_grid.tif")),
                ("ramp_off_grid", format!("{base}/cog/ramp_off_grid.tif")),
            ],
            CLASS_BBOX,
            4326,
        )];
        (cogs, features)
    })
    .await
}

fn class_window(resolution: f64) -> WindowReq {
    WindowReq {
        bbox: Bbox::new(CLASS_BBOX[0], CLASS_BBOX[1], CLASS_BBOX[2], CLASS_BBOX[3]),
        resolution,
        time: None,
    }
}

async fn read_assets(base: &str, assets: &[&str], req: WindowReq) -> (StacSrc, RasterChunk) {
    let mut search = StacSearch::new(base, "s2", assets[0], CLASS_BBOX);
    search.assets = assets.iter().map(|asset| asset.to_string()).collect();
    search.value_kinds = assets
        .iter()
        .filter(|asset| asset.starts_with("scl"))
        .map(|asset| (asset.to_string(), ValueKind::Categorical))
        .collect();
    let src = open_search(search).await;
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    (src, chunk)
}

fn assert_coarse_codes(chunk: &RasterChunk, band: usize, origin_x: f64, origin_y: f64) {
    each_pixel(chunk, |bi, x, y, got| {
        if bi != band {
            return;
        }
        let col = ((x - origin_x) / COARSE_CELL).floor() as usize;
        let row = ((origin_y - y) / COARSE_CELL).floor() as usize;
        assert_eq!(
            got,
            coarse_code(col, row),
            "({x:.5},{y:.5}) pulled at {}",
            chunk.resolution
        );
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_coarser_categorical_asset_takes_the_code_of_its_pixel_under_each_fine_cell() {
    let (base, _mock) = start_mixed_resolution_mock().await;
    let req = class_window(CELL);
    let (src, mixed) = read_assets(&base, &["red", "scl"], req).await;
    assert_eq!(src.grid().base_resolution, CELL);
    assert_coarse_codes(&mixed, 1, ORIGIN_X, ORIGIN_Y);

    let (_, red_only) = read_assets(&base, &["red"], req).await;
    assert_eq!(
        bits(mixed.bands.band(0).unwrap().to_raster().unwrap().data()),
        bits(red_only.bands.band(0).unwrap().to_raster().unwrap().data())
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_coarser_categorical_asset_off_the_fine_grid_keeps_its_codes_at_every_resolution() {
    let (base, _mock) = start_mixed_resolution_mock().await;
    for resolution in [CELL, 2.0 * CELL, 4.0 * CELL] {
        let req = class_window(resolution);
        let (src, mixed) = read_assets(&base, &["scl_off_grid", "red"], req).await;
        let grid = src.grid();
        assert_eq!(
            (grid.origin_x, grid.origin_y, grid.base_resolution),
            (ORIGIN_X, ORIGIN_Y, CELL),
            "the source grid is not the finest asset's"
        );
        assert_coarse_codes(&mixed, 0, ORIGIN_X + OFF_GRID, ORIGIN_Y - OFF_GRID);

        let (_, red_only) = read_assets(&base, &["red"], req).await;
        assert_eq!(
            bits(mixed.bands.band(1).unwrap().to_raster().unwrap().data()),
            bits(red_only.bands.band(0).unwrap().to_raster().unwrap().data()),
            "red pulled at {resolution}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_continuous_asset_off_the_grid_at_the_base_resolution_reads_where_it_lies() {
    let (base, _mock) = start_mixed_resolution_mock().await;
    for resolution in [CELL, 2.0 * CELL, 4.0 * CELL] {
        let (src, mixed) =
            read_assets(&base, &["red", "ramp_off_grid"], class_window(resolution)).await;
        assert_eq!(
            (src.grid().origin_x, src.grid().origin_y),
            (ORIGIN_X, ORIGIN_Y)
        );
        let margin = 2.0 * resolution;
        let mut checked = 0;
        each_pixel(&mixed, |bi, x, y, got| {
            let inside = x > CLASS_BBOX[0] + margin
                && x < CLASS_BBOX[2] - margin
                && y > CLASS_BBOX[1] + margin
                && y < CLASS_BBOX[3] - margin;
            if bi != 1 || !inside {
                return;
            }
            checked += 1;
            assert!(
                (got - ramp(x, y)).abs() < 1e-6,
                "({x:.5},{y:.5}) pulled at {resolution}: {got} against {}",
                ramp(x, y)
            );
        });
        assert!(checked > 0, "no interior pixel at {resolution}");
    }
}

const MASKED_COLS: usize = 70;
const MASKED_ROWS: usize = 40;
const MASKED_BBOX: [f64; 4] = [
    ORIGIN_X,
    ORIGIN_Y - MASKED_ROWS as f64 * CELL,
    ORIGIN_X + MASKED_COLS as f64 * CELL,
    ORIGIN_Y,
];
const CLEAR_CODE: f64 = 4.0;
const CLOUD_CODE: f64 = 9.0;
// cloud values sit far above every item's shifted scene values
const CLOUD_VALUE: f64 = 9000.0;

struct MaskedItem {
    id: &'static str,
    datetime: &'static str,
    shift: f64,
    clouded_spans: &'static [(usize, usize)],
}

// newest first, cloud edges on even columns, which are coarse pixel edges too
static MASKED_ITEMS: [MaskedItem; 3] = [
    MaskedItem {
        id: "newest",
        datetime: "2024-06-03T00:00:00Z",
        shift: 0.0,
        clouded_spans: &[(0, 30)],
    },
    MaskedItem {
        id: "middle",
        datetime: "2024-06-02T00:00:00Z",
        shift: 100.0,
        clouded_spans: &[(20, 50)],
    },
    MaskedItem {
        id: "oldest",
        datetime: "2024-06-01T00:00:00Z",
        shift: 1000.0,
        clouded_spans: &[(20, 30), (40, 60)],
    },
];

impl MaskedItem {
    fn clouded(&self, col: usize) -> bool {
        self.clouded_spans
            .iter()
            .any(|&(start, end)| (start..end).contains(&col))
    }
}

struct MaskedColumns {
    cols: std::ops::Range<usize>,
    latest: Option<f64>,
    median: Option<f64>,
    count: Option<f64>,
}

// worked out by hand from the items clear in each column range, latest and median as shifts on the scene
static MASKED_EXPECTED: [MaskedColumns; 6] = [
    MaskedColumns {
        cols: 0..20,
        latest: Some(100.0),
        median: Some(550.0),
        count: Some(2.0),
    },
    MaskedColumns {
        cols: 20..30,
        latest: None,
        median: None,
        count: None,
    },
    MaskedColumns {
        cols: 30..40,
        latest: Some(0.0),
        median: Some(500.0),
        count: Some(2.0),
    },
    MaskedColumns {
        cols: 40..50,
        latest: Some(0.0),
        median: Some(0.0),
        count: Some(1.0),
    },
    MaskedColumns {
        cols: 50..60,
        latest: Some(0.0),
        median: Some(50.0),
        count: Some(2.0),
    },
    MaskedColumns {
        cols: 60..70,
        latest: Some(0.0),
        median: Some(100.0),
        count: Some(3.0),
    },
];

async fn start_masked_mock(format: SampleFormat) -> (String, Arc<Mock>) {
    start_mock_with(move |base| {
        let fine = CogParams {
            format,
            // no scene value or quality code is 0
            nodata: Some(format.integer_range().map_or(f64::NAN, |_| 0.0).into()),
            ..class_params()
        };
        let coarse = CogParams {
            pixel_width: COARSE_CELL,
            pixel_height: COARSE_CELL,
            ..fine.clone()
        };
        let mut cogs = std::collections::HashMap::new();
        let mut features = Vec::new();
        for item in &MASKED_ITEMS {
            let data = grid_cog(&fine, MASKED_COLS, MASKED_ROWS, |col, row| {
                let ground = elevation(
                    ORIGIN_X + (col as f64 + 0.5) * CELL,
                    ORIGIN_Y - (row as f64 + 0.5) * CELL,
                );
                match item.clouded(col) {
                    true => ground + CLOUD_VALUE,
                    false => ground + item.shift,
                }
            });
            let code = |col: usize| match item.clouded(col) {
                true => CLOUD_CODE,
                false => CLEAR_CODE,
            };
            let mask = grid_cog(&fine, MASKED_COLS, MASKED_ROWS, |col, _| code(col));
            let coarse_mask = grid_cog(&coarse, MASKED_COLS / 2, MASKED_ROWS / 2, |col, _| {
                code(2 * col)
            });
            let names =
                ["data", "mask", "mask_coarse"].map(|asset| format!("{}_{asset}.tif", item.id));
            for (name, bytes) in names.iter().zip([data, mask, coarse_mask]) {
                cogs.insert(name.clone(), bytes);
            }
            features.push(asset_item(
                item.id,
                item.datetime,
                &[
                    ("data", format!("{base}/cog/{}", names[0])),
                    ("mask", format!("{base}/cog/{}", names[1])),
                    ("mask_coarse", format!("{base}/cog/{}", names[2])),
                ],
                MASKED_BBOX,
                4326,
            ));
        }
        (cogs, features)
    })
    .await
}

async fn read_masked(base: &str, mask_asset: &str, composite: Composite) -> RasterChunk {
    let mut search = StacSearch::new(base, "s2", "data", MASKED_BBOX);
    search.composite = composite;
    search.item_mask = Some(ItemMask {
        asset: mask_asset.into(),
        valid_values: vec![CLEAR_CODE],
    });
    let src = open_search(search).await;
    assert_eq!(src.bands(), 1, "the mask asset became a band");
    assert_eq!(src.grid().base_resolution, CELL);
    let req = WindowReq {
        bbox: Bbox::new(
            MASKED_BBOX[0],
            MASKED_BBOX[1],
            MASKED_BBOX[2],
            MASKED_BBOX[3],
        ),
        resolution: CELL,
        time: None,
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), 1, "the mask asset became a band");
    chunk
}

type ExpectedForComposite = fn(&MaskedColumns) -> Option<f64>;

async fn assert_item_mask_composites(mask_asset: &str) {
    let (base, _mock) = start_masked_mock(SampleFormat::F64).await;
    let cases: [(Composite, ExpectedForComposite); 3] = [
        (Composite::Latest, |columns| columns.latest),
        (Composite::Median, |columns| columns.median),
        (Composite::Count, |columns| columns.count),
    ];
    for (composite, expected_in) in cases {
        let chunk = read_masked(&base, mask_asset, composite).await;
        let mut bare = 0;
        each_pixel(&chunk, |_, x, y, got| {
            let col = ((x - ORIGIN_X) / CELL).floor() as usize;
            let columns = MASKED_EXPECTED
                .iter()
                .find(|columns| columns.cols.contains(&col))
                .expect("every column has a case");
            match (expected_in(columns), composite) {
                (None, _) => {
                    bare += 1;
                    assert!(
                        got.is_nan(),
                        "{composite:?} {mask_asset} col {col}: {got}, every item is clouded"
                    );
                }
                (Some(count), Composite::Count) => close(got, count, (x, y)),
                (Some(shift), _) => close(got, elevation(x, y) + shift, (x, y)),
            }
        });
        assert_eq!(bare, 10 * MASKED_ROWS, "{composite:?} {mask_asset}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_item_mask_drops_each_items_clouded_pixels_before_the_composite() {
    assert_item_mask_composites("mask").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_coarser_item_mask_masks_each_fine_cell_by_the_code_under_it() {
    assert_item_mask_composites("mask_coarse").await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_item_mask_masks_native_integer_bands() {
    let (base, _mock) = start_masked_mock(SampleFormat::U16).await;
    let chunk = read_masked(&base, "mask", Composite::Latest).await;
    assert_eq!(
        Dtype::of(chunk.bands.band(0).unwrap()),
        Dtype::U16 { nodata: Some(0) }
    );
    let mut bare = 0;
    each_pixel(&chunk, |_, x, y, got| {
        let col = ((x - ORIGIN_X) / CELL).floor() as usize;
        let columns = MASKED_EXPECTED
            .iter()
            .find(|columns| columns.cols.contains(&col))
            .expect("every column has a case");
        match columns.latest {
            None => {
                bare += 1;
                assert!(got.is_nan(), "col {col}: {got}, every item is clouded");
            }
            Some(shift) => assert_eq!(got, (elevation(x, y) + shift).round(), "col {col}"),
        }
    });
    assert_eq!(bare, 10 * MASKED_ROWS);
}

// the older item sits this far above the newer one everywhere
const OLDER_SHIFT: f64 = 1000.0;

fn whole_elevation(col: usize, row: usize) -> f64 {
    elevation(
        ORIGIN_X + (col as f64 + 0.5) * CELL,
        ORIGIN_Y - (row as f64 + 0.5) * CELL,
    )
    .round()
}

fn newer_holed(row: usize) -> bool {
    (100..120).contains(&row)
}

async fn start_u16_mock(nodata: Option<f64>) -> (String, Arc<Mock>) {
    start_mock_with(move |base| {
        let params = CogParams {
            format: SampleFormat::U16,
            nodata: nodata.map(Into::into),
            ..class_params()
        };
        let newer = grid_cog(&params, CLASS_COLS, CLASS_ROWS, |col, row| {
            match nodata.is_some() && newer_holed(row) {
                true => f64::NAN,
                false => whole_elevation(col, row),
            }
        });
        let older = grid_cog(&params, CLASS_COLS, CLASS_ROWS, |col, row| {
            whole_elevation(col, row) + OLDER_SHIFT
        });
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("newer.tif".into(), newer);
        cogs.insert("older.tif".into(), older);
        let features = vec![
            item(
                "newer",
                "2024-06-02T00:00:00Z",
                &format!("{base}/cog/newer.tif"),
                CLASS_BBOX,
                4326,
            ),
            item(
                "older",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/older.tif"),
                CLASS_BBOX,
                4326,
            ),
        ];
        (cogs, features)
    })
    .await
}

type CompositeOf = fn(Option<f64>, f64) -> f64;

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn stac_composites_keep_the_asset_dtype_or_widen_to_f64() {
    let (base, _mock) = start_u16_mock(Some(0.0)).await;
    let asset = Dtype::U16 { nodata: Some(0) };
    let cases: [(Composite, Dtype, CompositeOf); 6] = [
        (Composite::Latest, asset, |newer, older| {
            newer.unwrap_or(older)
        }),
        (Composite::Min, asset, |newer, older| {
            newer.map_or(older, |newer| newer.min(older))
        }),
        (Composite::Max, asset, |newer, older| {
            newer.map_or(older, |newer| newer.max(older))
        }),
        (Composite::Mean, Dtype::F64, |newer, older| {
            newer.map_or(older, |newer| (newer + older) / 2.0)
        }),
        (Composite::Median, Dtype::F64, |newer, older| {
            newer.map_or(older, |newer| (newer + older) / 2.0)
        }),
        (Composite::Count, Dtype::F64, |newer, _| {
            newer.map_or(1.0, |_| 2.0)
        }),
    ];
    let req = WindowReq {
        bbox: Bbox::new(CLASS_BBOX[0], CLASS_BBOX[1], CLASS_BBOX[2], CLASS_BBOX[3]),
        resolution: CELL,
        time: None,
    };
    for (composite, dtype, expected) in cases {
        let mut search = StacSearch::new(&base, "u16", "data", CLASS_BBOX);
        search.composite = composite;
        let src = open_search(search).await;
        let mut graph = Graph::new();
        let node = graph.add_source(Box::new(src));
        let engine = Engine::new(graph, 64 << 20).unwrap();
        assert_eq!(
            engine.caps(node).raster().dtypes.band(0),
            dtype,
            "{composite:?}"
        );
        let chunk = engine.pull(node, req).await.unwrap().into_raster().unwrap();
        let band = chunk.bands.band(0).unwrap();
        assert_eq!(Dtype::of(band), dtype, "{composite:?}");
        let values = band.to_raster().unwrap();
        assert_eq!(values.width(), CLASS_COLS);
        for (index, got) in values.data().iter().enumerate() {
            let (col, row) = (index % CLASS_COLS, index / CLASS_COLS);
            let older = whole_elevation(col, row) + OLDER_SHIFT;
            let newer = (!newer_holed(row)).then(|| whole_elevation(col, row));
            assert_eq!(
                *got,
                expected(newer, older),
                "{composite:?} col {col} row {row}"
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_stac_integer_asset_without_nodata_is_refused_at_open() {
    let (base, _mock) = start_u16_mock(None).await;
    let search = StacSearch::new(&base, "u16", "data", CLASS_BBOX);
    let opened = tokio::task::spawn_blocking(move || StacSrc::open(&search))
        .await
        .unwrap();
    let Err(error) = opened else {
        panic!("a u16 asset with no nodata opened");
    };
    assert!(error.to_string().contains("no nodata"), "{error}");
}

async fn open_polled(base: &str) -> Arc<StacSrc> {
    let mut search = StacSearch::new(base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    search.polled = true;
    Arc::new(open_search(search).await)
}

fn engine_over(source: Arc<StacSrc>) -> (Engine, geoplumb::NodeId) {
    let mut graph = Graph::new();
    let node = graph.add_shared_source(source);
    (Engine::new(graph, 64 << 20).unwrap(), node)
}

async fn pull_seam(engine: &Engine, node: geoplumb::NodeId) -> RasterChunk {
    let chunk = engine.pull(node, SEAM).await.unwrap();
    chunk.into_raster().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_polled_search_serves_scenes_added_and_removed_after_the_first_pull() {
    let (base, mock) = start_mock().await;
    let recent = mock.features.lock().unwrap().split_off(1);
    let (engine, node) = engine_over(open_polled(&base).await);
    assert_seam_at(&pull_seam(&engine, node).await, |_| 1000.0);

    mock.features.lock().unwrap().extend(recent);
    let searches = mock.searches.load(Ordering::SeqCst);
    engine.refresh_sources().await.unwrap();
    assert_eq!(mock.searches.load(Ordering::SeqCst), searches + 1);
    assert_seam_mosaic(&pull_seam(&engine, node).await);

    mock.features.lock().unwrap().remove(0);
    engine.refresh_sources().await.unwrap();
    assert_seam_at(&pull_seam(&engine, node).await, |in_hole| match in_hole {
        true => f64::NAN,
        false => 0.0,
    });

    let mut invalidations = engine.subscribe();
    engine.refresh_sources().await.unwrap();
    assert!(
        invalidations.try_recv().is_err(),
        "a search with the same scenes dropped cached chunks"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_poll_drops_the_chunks_of_a_search_past_the_cached_limit() {
    const CACHED_SEARCHES: i64 = 256;
    let (base, mock) = start_mock().await;
    let recent = mock.features.lock().unwrap().split_off(1);
    let source = open_polled(&base).await;
    let (engine, node) = engine_over(source.clone());
    assert_seam_at(&pull_seam(&engine, node).await, |_| 1000.0);

    let one_cell = Bbox {
        max_x: SEAM.bbox.min_x + CELL,
        min_y: SEAM.bbox.max_y - CELL,
        ..SEAM.bbox
    };
    for hour in 0..CACHED_SEARCHES {
        let interval = TimeInterval::new(hour * 3_600_000, (hour + 1) * 3_600_000);
        let req = SEAM.with_window(one_cell, CELL).with_time(Some(interval));
        source.read(&req).await.unwrap();
    }
    mock.features.lock().unwrap().extend(recent);
    engine.refresh_sources().await.unwrap();
    assert_seam_mosaic(&pull_seam(&engine, node).await);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_search_that_is_not_polled_is_not_repeated() {
    let (base, mock) = start_mock().await;
    let (engine, node) = engine_over(Arc::new(open_src(&base).await));
    pull_seam(&engine, node).await;
    let searches = mock.searches.load(Ordering::SeqCst);
    engine.refresh_sources().await.unwrap();
    assert_eq!(mock.searches.load(Ordering::SeqCst), searches);
}

/// a file server that takes only requests with a token it issued. the first token is about to expire
/// and is good for one request, the second is good for a day
struct TokenGate {
    mock: Arc<Mock>,
    issued: AtomicUsize,
    first_token_requests: AtomicUsize,
}

async fn issue_token(State(gate): State<Arc<TokenGate>>) -> String {
    let number = gate.issued.fetch_add(1, Ordering::SeqCst) + 1;
    let lifetime_seconds = if number == 1 { 30 } else { 86_400 };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap();
    let expiry = format_rfc3339((now.as_secs() as i64 + lifetime_seconds) * 1000);
    serde_json::json!({ "token": format!("se=x%3Ay&sig=secret{number}"), "msft:expiry": expiry })
        .to_string()
}

async fn serve_signed_cog(
    State(gate): State<Arc<TokenGate>>,
    name: Path<String>,
    Query(query): Query<std::collections::HashMap<String, String>>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    let accepted = match query.get("sig").map(String::as_str) {
        Some("secret1") => gate.first_token_requests.fetch_add(1, Ordering::SeqCst) == 0,
        Some("secret2") => query["se"] == "x:y",
        _ => false,
    };
    if !accepted {
        return (StatusCode::CONFLICT, Vec::new());
    }
    serve_cog(State(gate.mock.clone()), name, headers).await
}

async fn start_signed_mock() -> (String, Arc<TokenGate>) {
    let (listener, mock) = bind_mock(|base| {
        let mut cogs = std::collections::HashMap::new();
        cogs.insert("signed_left.tif".into(), cog(0, 300, 400, 0.0, false));
        cogs.insert("signed_right.tif".into(), cog(300, 300, 400, 0.0, false));
        let features = vec![
            item(
                "left",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/signed_left.tif"),
                [7.0, 46.6, 7.3, 47.0],
                4326,
            ),
            item(
                "right",
                "2024-06-01T00:00:00Z",
                &format!("{base}/cog/signed_right.tif"),
                [7.3, 46.6, 7.6, 47.0],
                4326,
            ),
        ];
        (cogs, features)
    })
    .await;
    let base = mock.base.clone();
    let gate = Arc::new(TokenGate {
        mock: mock.clone(),
        issued: AtomicUsize::new(0),
        first_token_requests: AtomicUsize::new(0),
    });
    let app = axum::Router::new()
        .route("/search", get(serve_search))
        .with_state(mock)
        .merge(
            axum::Router::new()
                .route("/token", get(issue_token))
                .route("/cog/{name}", get(serve_signed_cog))
                .with_state(gate.clone()),
        )
        .route("/refused", get(|| async { StatusCode::FORBIDDEN }));
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (base, gate)
}

fn signed_search(base: &str, token_path: Option<&str>) -> StacSearch {
    let mut search = StacSearch::new(base, "test-dem", "data", [7.0, 46.6, 7.6, 47.0]);
    search.sas_token = token_path.map(|path| SasTokenService {
        url: format!("{base}{path}"),
        storage_host: base.trim_start_matches("http://").to_string(),
    });
    search
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn every_reader_signs_with_one_token_and_replaces_it_before_it_expires() {
    let (base, gate) = start_signed_mock().await;
    let src = open_search(signed_search(&base, Some("/token"))).await;
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(src));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let chunk = engine.pull(node, SEAM).await.unwrap();
    assert_seam_at(chunk.raster().unwrap(), |_| 0.0);
    assert_eq!(gate.first_token_requests.load(Ordering::SeqCst), 1);
    assert_eq!(gate.issued.load(Ordering::SeqCst), 2);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_token_fails_naming_the_token_url_and_the_account() {
    let (base, gate) = start_signed_mock().await;
    let open = |search: StacSearch| {
        tokio::task::spawn_blocking(move || StacSrc::open(&search).err().unwrap().to_string())
    };
    let refused = open(signed_search(&base, Some("/refused"))).await.unwrap();
    assert!(
        refused.contains(&format!("{base}/refused refused a token: status 403")),
        "{refused}"
    );
    assert!(refused.contains("may require an account"), "{refused}");

    // the first token has no request left
    gate.first_token_requests.store(1, Ordering::SeqCst);
    let rejected = open(signed_search(&base, Some("/token"))).await.unwrap();
    assert!(
        rejected.contains(&format!("refused the token of {base}/token: status 409")),
        "{rejected}"
    );
    assert!(rejected.contains("may require an account"), "{rejected}");
    assert!(!rejected.contains("secret1"), "{rejected}");

    let unsigned = open(signed_search(&base, None)).await.unwrap();
    assert!(unsigned.contains("status 409"), "{unsigned}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_that_is_not_the_tokens_gets_requests_without_it() {
    let (base, gate) = start_signed_mock().await;
    let (listener, other) = bind_mock(|_| {
        let right = cog(300, 300, 400, 0.0, false);
        (
            std::collections::HashMap::from([("right.tif".to_string(), right)]),
            Vec::new(),
        )
    })
    .await;
    gate.mock.features.lock().unwrap()[1]["assets"]["data"]["href"] =
        format!("{}/cog/right.tif", other.base).into();
    let received = Arc::new(Mutex::new(Vec::new()));
    let recorded = received.clone();
    let serve = move |mock: State<Arc<Mock>>, name: Path<String>, uri: Uri, headers: HeaderMap| {
        recorded.lock().unwrap().push(uri.query().map(String::from));
        serve_cog(mock, name, headers)
    };
    let app = axum::Router::new()
        .route("/cog/{name}", get(serve))
        .with_state(other);
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let src = open_search(signed_search(&base, Some("/token"))).await;
    let chunk = src.read(&SEAM).await.unwrap().into_raster().unwrap();
    assert_seam_at(&chunk, |_| 0.0);
    let received = received.lock().unwrap();
    assert!(!received.is_empty());
    assert!(received.iter().all(Option::is_none), "{received:?}");
}

const ZONE_60: u16 = 32660;

fn zone_60_grid_across_180() -> (UtmGrid, [f64; 4]) {
    let grid = UtmGrid::at(ZONE_60, 179.97, 47.0, 400, 200);
    let points = to_lonlat(ZONE_60).convert_batch(&grid.boundary()).unwrap();
    let west = points.iter().map(|p| p.x).filter(|&x| x > 0.0);
    let east = points.iter().map(|p| p.x).filter(|&x| x < 0.0);
    let bbox = [
        west.fold(f64::INFINITY, f64::min),
        points.iter().map(|p| p.y).fold(f64::INFINITY, f64::min),
        east.fold(f64::NEG_INFINITY, f64::max),
        points.iter().map(|p| p.y).fold(f64::NEG_INFINITY, f64::max),
    ];
    assert!(bbox[0] > 179.9 && bbox[2] < -179.9, "{bbox:?}");
    (grid, bbox)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_item_across_180_degrees_is_read_on_both_sides_of_it() {
    let (grid, crossing) = zone_60_grid_across_180();
    let (base, _mock) = start_mock_with(|base| {
        // the anchor, 179.0 to 179.1 east
        let anchor = cog(172_000, 100, 100, 0.0, false);
        let cogs = std::collections::HashMap::from([
            ("anchor.tif".to_string(), anchor),
            ("crossing.tif".to_string(), grid.cog(0.0, false)),
        ]);
        let feature = |name: &str, year: u32, bbox: [f64; 4], epsg: u32| {
            let href = format!("{base}/cog/{name}.tif");
            item(name, &format!("{year}-06-01T00:00:00Z"), &href, bbox, epsg)
        };
        let features = vec![
            feature("anchor", 2024, [179.0, 46.9, 179.1, 47.0], 4326),
            feature("crossing", 2020, crossing, u32::from(ZONE_60)),
        ];
        (cogs, features)
    })
    .await;
    let search = StacSearch::new(&base, "test-s2", "data", [179.0, 46.9, 179.1, 47.0]);
    let src = open_search(search).await;
    assert_eq!(*src.crs(), Crs::wgs84());
    for west in [179.98, -179.985] {
        let req = WindowReq {
            bbox: Bbox::new(west, 46.975, west + 0.01, 46.985),
            resolution: CELL,
            time: None,
        };
        let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
        each_pixel(&chunk, |_, x, y, got| {
            // a cell is 76 m wide, and elevation changes by up to 1.6 across it
            let want = elevation(x, y);
            assert!((got - want).abs() < 0.1, "({x}, {y}): {got} vs {want}");
        });
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_projected_window_across_180_degrees_searches_the_blocks_beside_it() {
    let (grid, crossing) = zone_60_grid_across_180();
    let (base, mock) = start_mock_with(|base| {
        let cogs =
            std::collections::HashMap::from([("crossing.tif".to_string(), grid.cog(0.0, false))]);
        let href = format!("{base}/cog/crossing.tif");
        let epsg = u32::from(ZONE_60);
        let feature = item("crossing", "2024-06-01T00:00:00Z", &href, crossing, epsg);
        (cogs, vec![feature])
    })
    .await;
    let src = open_search(StacSearch::new(&base, "test-s2", "data", crossing)).await;
    let extent = src.extent().unwrap();
    assert!(extent.width() < 10_000.0, "{extent:?}");

    let req = grid.window(50, 50, 200, 100);
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let lonlat = to_lonlat(ZONE_60);
    let (mut west_of_180, mut east_of_180) = (0, 0);
    each_pixel(&chunk, |_, x, y, got| {
        let Coord3d { x: lon, y: lat, .. } = lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap();
        match lon > 0.0 {
            true => west_of_180 += 1,
            false => east_of_180 += 1,
        }
        close(got, elevation(lon, lat), (x, y));
    });
    assert!(west_of_180 > 1000 && east_of_180 > 1000);
    // the one at open, and the blocks 178 to 180 east and 180 to 178 west
    assert_eq!(mock.searches.load(Ordering::SeqCst), 3);
}

const FLAT_COLS: usize = 700;
const FLAT_ROWS: usize = 40;
const FLAT_BBOX: [f64; 4] = [
    ORIGIN_X,
    ORIGIN_Y - FLAT_ROWS as f64 * CELL,
    ORIGIN_X + FLAT_COLS as f64 * CELL,
    ORIGIN_Y,
];

struct FlatScene {
    datetime: &'static str,
    value: f64,
    cols: usize,
    clear: &'static [(usize, usize)],
}

static GAP_SCENES: [FlatScene; 5] = [
    FlatScene {
        datetime: "2024-06-25T10:00:00Z",
        value: 300.0,
        cols: 700,
        clear: &[(0, 600)],
    },
    FlatScene {
        datetime: "2024-06-18T01:00:00Z",
        value: 200.0,
        cols: 700,
        clear: &[(0, 300)],
    },
    FlatScene {
        datetime: "2024-06-15T10:00:00Z",
        value: 50.0,
        cols: 700,
        clear: &[(0, 100)],
    },
    // this scene ends at column 400, so the third chunk of a row finds four items and not five
    FlatScene {
        datetime: "2024-06-13T10:00:00Z",
        value: 100.0,
        cols: 400,
        clear: &[(0, 400)],
    },
    FlatScene {
        datetime: "2024-06-10T23:00:00Z",
        value: 400.0,
        cols: 700,
        clear: &[(0, 500), (600, 700)],
    },
];

async fn start_flat_scene_mock(scenes: &'static [FlatScene]) -> String {
    let (base, _mock) = start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        let mut features = Vec::new();
        for scene in scenes {
            let data = grid_cog(&class_params(), scene.cols, FLAT_ROWS, |_, _| scene.value);
            let mask = grid_cog(&class_params(), scene.cols, FLAT_ROWS, |col, _| match scene
                .clear
                .iter()
                .any(|&(start, end)| (start..end).contains(&col))
            {
                true => CLEAR_CODE,
                false => CLOUD_CODE,
            });
            let names = ["data", "mask"].map(|asset| format!("{asset}-{}.tif", scene.value));
            cogs.insert(names[0].clone(), data);
            cogs.insert(names[1].clone(), mask);
            let bbox = [
                FLAT_BBOX[0],
                FLAT_BBOX[1],
                ORIGIN_X + scene.cols as f64 * CELL,
                FLAT_BBOX[3],
            ];
            features.push(asset_item(
                scene.datetime,
                scene.datetime,
                &[
                    ("data", format!("{base}/cog/{}", names[0])),
                    ("mask", format!("{base}/cog/{}", names[1])),
                ],
                bbox,
                4326,
            ));
        }
        (cogs, features)
    })
    .await;
    base
}

fn gap_fill_search(base: &str, longest_gap_days: u32) -> StacSearch {
    let mut search = StacSearch::new(base, "s2", "data", FLAT_BBOX);
    search.datetime = Some("2024-06-15T00:00:00Z/2024-06-16T00:00:00Z".into());
    search.composite = Composite::GapFill {
        longest_gap_days,
        days_band: true,
    };
    search.item_mask = Some(ItemMask {
        asset: "mask".into(),
        valid_values: vec![CLEAR_CODE],
    });
    search
}

fn gap_window(time: Option<&str>) -> WindowReq {
    WindowReq {
        bbox: Bbox::new(FLAT_BBOX[0], FLAT_BBOX[1], FLAT_BBOX[2], FLAT_BBOX[3]),
        resolution: CELL,
        time: time.map(|time| TimeInterval::parse(time).unwrap()),
    }
}

fn assert_gap_columns(
    chunk: &RasterChunk,
    value_and_days_per_100_columns: [Option<(f64, f64)>; 7],
) {
    assert_eq!(chunk.bands.band_count(), 2);
    each_pixel(chunk, |band, x, y, got| {
        let hundred = ((x - ORIGIN_X) / CELL).floor() as usize / 100;
        match value_and_days_per_100_columns[hundred] {
            None => assert!(got.is_nan(), "columns {hundred}00 band {band}: {got}"),
            Some((value, days)) => close(got, [value, days][band], (x, y)),
        }
    });
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_fill_weights_the_nearest_clear_dates_by_their_days() {
    let base = start_flat_scene_mock(&GAP_SCENES).await;
    let read = async |longest_gap_days, time| {
        let src = open_search(gap_fill_search(&base, longest_gap_days)).await;
        assert_eq!(src.bands(), 2);
        let window = gap_window(time);
        src.read(&window).await.unwrap().into_raster().unwrap()
    };
    let twelve_days = 100.0 + 200.0 * 2.0 / 12.0;
    let fifteen_days = 400.0 - 100.0 * 5.0 / 15.0;
    let want = [
        Some((50.0, 0.0)),
        Some((140.0, 2.0)),
        Some((140.0, 2.0)),
        Some((twelve_days, 2.0)),
        Some((fifteen_days, 5.0)),
        None,
        None,
    ];
    assert_gap_columns(&read(15, None).await, want);
    let mut without_the_longest = want;
    without_the_longest[4] = None;
    assert_gap_columns(&read(14, None).await, without_the_longest);

    let next_day = Some("2024-06-16T00:00:00Z/2024-06-17T00:00:00Z");
    let moved = read(15, next_day).await;
    assert_gap_columns(
        &moved,
        [
            Some((50.0 + 150.0 / 3.0, 1.0)),
            Some((160.0, 2.0)),
            Some((160.0, 2.0)),
            Some((100.0 + 200.0 * 3.0 / 12.0, 3.0)),
            Some((400.0 - 100.0 * 6.0 / 15.0, 6.0)),
            None,
            None,
        ],
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_fill_pulled_in_chunks_equals_the_whole_window() {
    let base = start_flat_scene_mock(&GAP_SCENES).await;
    let src = Arc::new(open_search(gap_fill_search(&base, 15)).await);
    let whole = src
        .read(&gap_window(None))
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    let (engine, node) = engine_over(src);
    let chunked = engine
        .pull(node, gap_window(None))
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    for band in 0..2 {
        let cells =
            |chunk: &RasterChunk| bits(chunk.bands.band(band).unwrap().to_raster().unwrap().data());
        assert_eq!(cells(&chunked), cells(&whole), "band {band}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_fill_takes_one_date_and_a_gap_of_two_days_or_more() {
    let base = start_flat_scene_mock(&GAP_SCENES).await;
    let src = open_search(gap_fill_search(&base, 15)).await;
    let two_days = gap_window(Some("2024-06-15T00:00:00Z/2024-06-17T00:00:00Z"));
    let error = src.read(&two_days).await.unwrap_err().to_string();
    assert!(error.contains("one utc date"), "{error}");

    let mut undated = gap_fill_search(&base, 15);
    undated.datetime = None;
    let error = undated.searched_time(None).unwrap_err().to_string();
    assert!(error.contains("needs a datetime"), "{error}");
    let error = gap_fill_search(&base, 1).searched_time(None).unwrap_err();
    assert!(error.to_string().contains("longest_gap_days"), "{error}");
    let endless = gap_fill_search(&base, u32::MAX);
    let error = endless.searched_time(None).unwrap_err().to_string();
    assert!(error.contains("years 0 to 9999"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_fill_with_no_hole_left_reads_no_further_date() {
    let (base, _mock) = start_mock_with(|base| {
        let mut cogs = std::collections::HashMap::new();
        let mut features = Vec::new();
        for day in 1..=15 {
            let name = format!("day-{day}.tif");
            // the scenes of the first days are listed with a cog the mock cannot serve
            if day > 5 {
                cogs.insert(
                    name.clone(),
                    grid_cog(&class_params(), FLAT_COLS, FLAT_ROWS, |_, _| f64::from(day)),
                );
            }
            features.push(item(
                &name,
                &format!("2024-06-{day:02}T10:00:00Z"),
                &format!("{base}/cog/{name}"),
                FLAT_BBOX,
                4326,
            ));
        }
        (cogs, features)
    })
    .await;
    let mut search = gap_fill_search(&base, 30);
    search.item_mask = None;
    let src = open_search(search).await;
    let chunk = src
        .read(&gap_window(None))
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    assert_gap_columns(&chunk, [Some((15.0, 0.0)); 7]);
}

const EVERY_COLUMN: &[(usize, usize)] = &[(0, FLAT_COLS)];

const fn clear_scene(datetime: &'static str, value: f64) -> FlatScene {
    FlatScene {
        datetime,
        value,
        cols: FLAT_COLS,
        clear: EVERY_COLUMN,
    }
}

async fn read_flat(scenes: &'static [FlatScene], longest_gap_days: u32) -> RasterChunk {
    let base = start_flat_scene_mock(scenes).await;
    let src = open_search(gap_fill_search(&base, longest_gap_days)).await;
    let window = gap_window(None);
    src.read(&window).await.unwrap().into_raster().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_newest_clear_scene_of_a_day_fills_the_gap() {
    static SCENES: [FlatScene; 4] = [
        clear_scene("2024-06-13T09:00:00Z", 900.0),
        clear_scene("2024-06-13T11:00:00Z", 100.0),
        clear_scene("2024-06-17T09:00:00Z", 800.0),
        clear_scene("2024-06-17T11:00:00Z", 200.0),
    ];
    assert_gap_columns(&read_flat(&SCENES, 10).await, [Some((150.0, 2.0)); 7]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn scenes_of_one_instant_fill_the_same_way_in_any_listing_order() {
    static LISTED: [FlatScene; 3] = [
        clear_scene("2024-06-13T10:00:00Z", 100.0),
        clear_scene("2024-06-13T10:00:00Z", 300.0),
        clear_scene("2024-06-17T10:00:00Z", 200.0),
    ];
    static LISTED_OTHERWISE: [FlatScene; 3] = [
        clear_scene("2024-06-13T10:00:00Z", 300.0),
        clear_scene("2024-06-13T10:00:00Z", 100.0),
        clear_scene("2024-06-17T10:00:00Z", 200.0),
    ];
    for scenes in [&LISTED, &LISTED_OTHERWISE] {
        assert_gap_columns(&read_flat(scenes, 10).await, [Some((150.0, 2.0)); 7]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_fill_searches_to_the_ends_of_its_longest_gap() {
    static LATE_PARTNER: [FlatScene; 2] = [
        clear_scene("2024-06-14T10:00:00Z", 100.0),
        clear_scene("2024-06-24T23:59:59Z", 200.0),
    ];
    static EARLY_PARTNER: [FlatScene; 2] = [
        clear_scene("2024-06-06T00:00:00Z", 200.0),
        clear_scene("2024-06-16T10:00:00Z", 100.0),
    ];
    for scenes in [&LATE_PARTNER, &EARLY_PARTNER] {
        assert_gap_columns(&read_flat(scenes, 10).await, [Some((110.0, 1.0)); 7]);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_days_band_is_continuous_and_can_be_left_out() {
    let base = start_flat_scene_mock(&GAP_SCENES).await;
    let mut search = gap_fill_search(&base, 15);
    search.value_kinds = BTreeMap::from([("data".to_string(), ValueKind::Peak)]);
    let (engine, node) = engine_over(Arc::new(open_search(search.clone()).await));
    let kinds = engine.caps(node).raster().value_kinds.clone();
    assert_eq!(
        [kinds.band(0), kinds.band(1)],
        [ValueKind::Peak, ValueKind::Continuous]
    );

    search.composite = Composite::GapFill {
        longest_gap_days: 15,
        days_band: false,
    };
    let src = open_search(search).await;
    assert_eq!(src.bands(), 1);
    let window = gap_window(None);
    let chunk = src.read(&window).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), 1);
}

async fn start_crowded_mock(crowd_bbox: [f64; 4]) -> String {
    let (base, _mock) = start_mock_with(|base| {
        let href = format!("{base}/cog/scene.tif");
        let mut features = vec![item(
            "scene",
            "2024-06-15T12:00:00Z",
            &href,
            FLAT_BBOX,
            4326,
        )];
        features.extend((0..1001).map(|index| {
            item(
                &format!("crowd-{index}"),
                "2024-06-15T10:00:00Z",
                &format!("{base}/cog/crowd-{index}.tif"),
                crowd_bbox,
                4326,
            )
        }));
        let scene = grid_cog(&class_params(), FLAT_COLS, FLAT_ROWS, |_, _| 5.0);
        (
            std::collections::HashMap::from([("scene.tif".to_string(), scene)]),
            features,
        )
    })
    .await;
    base
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_fill_searches_the_layers_bbox_and_not_the_block_around_it() {
    let elsewhere_in_the_block = [6.1, 46.1, 6.2, 46.2];
    let base = start_crowded_mock(elsewhere_in_the_block).await;
    let mut search = gap_fill_search(&base, 30);
    search.item_mask = None;
    search.bbox[2] = ORIGIN_X + 300.0 * CELL;
    let src = open_search(search).await;
    let window = gap_window(None);
    let chunk = src.read(&window).await.unwrap().into_raster().unwrap();
    let inside = Some((5.0, 0.0));
    assert_gap_columns(&chunk, [inside, inside, inside, None, None, None, None]);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_fill_over_too_many_scenes_is_refused_when_it_is_opened() {
    let base = start_crowded_mock(FLAT_BBOX).await;
    let search = gap_fill_search(&base, 30);
    let opened = tokio::task::spawn_blocking(move || StacSrc::open(&search)).await;
    let Err(error) = opened.unwrap() else {
        panic!("a layer over 1002 scenes opened");
    };
    let error = error.to_string();
    assert!(error.contains("longest_gap_days = 30"), "{error}");
}
