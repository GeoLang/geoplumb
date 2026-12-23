//! cog-backed source: overview selection, decimation past the pyramid,
//! nan padding outside the file, multi-band files, and the http range
//! transport

mod odd_overview_fixture;

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::thread::ThreadId;
use std::time::Duration;

use axum::extract::State;
use axum::http::{HeaderMap, StatusCode, header};
use axum::routing::get;
use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::{CogSrc, Hillshade, RasterSrc, RemoteRange, Reproject};
use geoplumb::export::{ExportGrid, TiffOptions, write_geotiff};
use geoplumb::{Bbox, Crs, Engine, Graph, WindowReq};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Nodata, RangeRead, Raster,
    write_cog, write_cog_bands,
};

const W: usize = 600;
const H: usize = 400;
const CELL: f64 = 0.001;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

fn dem() -> Raster {
    plane(0)
}

/// band `b` of the multi-band fixture: the same scene scaled per band, so
/// a swapped or duplicated band is visible in both value and shape
fn plane(b: usize) -> Raster {
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            let lon = ORIGIN_X + (col as f64 + 0.5) * CELL;
            let lat = ORIGIN_Y - (row as f64 + 0.5) * CELL;
            let v = 500.0 + 200.0 * ((lon * 8.0).sin() * (lat * 8.0).cos());
            data.push(v * (b as f64 + 1.0));
        }
    }
    Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap()
}

const BANDS: usize = 3;

fn banded() -> BandedRaster {
    BandedRaster::new((0..BANDS).map(plane).collect()).unwrap()
}

fn params(overview_levels: u32) -> CogParams {
    CogParams {
        tile_width: 64,
        tile_height: 64,
        overview_levels,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_width: CELL,
        pixel_height: CELL,
        compression: Compression::None,
        ..CogParams::default()
    }
}

fn cog_bytes(overview_levels: u32) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(&dem(), &params(overview_levels), &mut buf).unwrap();
    buf.into_inner()
}

fn cog3_bytes(overview_levels: u32) -> Vec<u8> {
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog_bands(&banded(), &params(overview_levels), &mut buf).unwrap();
    buf.into_inner()
}

struct MemRange {
    data: Vec<u8>,
    fetched: Arc<AtomicUsize>,
}

impl MemRange {
    fn new(data: Vec<u8>) -> Self {
        MemRange {
            data,
            fetched: Arc::new(AtomicUsize::new(0)),
        }
    }
}

impl RangeRead for MemRange {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>, terrano_core::Error> {
        self.fetched.fetch_add(len as usize, Ordering::SeqCst);
        self.data.as_slice().read_range(offset, len)
    }
}

/// tile reads in arrival order, tagged by the reading thread: each chunk
/// read runs on its own blocking thread
#[derive(Default)]
struct ReadLog {
    readers: Mutex<Vec<ThreadId>>,
    second_read: Condvar,
    armed: AtomicBool,
}

/// how long the first armed read waits for a read from another chunk
const SECOND_READ_WAIT: Duration = Duration::from_secs(2);

struct GatedRange {
    data: Vec<u8>,
    log: Arc<ReadLog>,
}

impl RangeRead for GatedRange {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>, terrano_core::Error> {
        if self.log.armed.load(Ordering::SeqCst) {
            let mut readers = self.log.readers.lock().unwrap();
            readers.push(std::thread::current().id());
            self.log.second_read.notify_all();
            if readers.len() == 1 {
                let _ = self
                    .log
                    .second_read
                    .wait_timeout_while(readers, SECOND_READ_WAIT, |readers| readers.len() == 1)
                    .unwrap();
            }
        }
        self.data.as_slice().read_range(offset, len)
    }
}

fn mem_src() -> RasterSrc {
    RasterSrc::new(
        BandedRaster::new(vec![dem()]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

fn mem_src3() -> RasterSrc {
    RasterSrc::new(
        banded(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

fn window(px0: usize, py0: usize, px1: usize, py1: usize) -> Bbox {
    Bbox {
        min_x: ORIGIN_X + px0 as f64 * CELL,
        max_x: ORIGIN_X + px1 as f64 * CELL,
        max_y: ORIGIN_Y - py0 as f64 * CELL,
        min_y: ORIGIN_Y - py1 as f64 * CELL,
    }
}

fn engine_of(src: impl Source + 'static) -> (Engine, geoplumb::NodeId) {
    let mut g = Graph::new();
    let n = g.add_source(Box::new(src));
    (Engine::new(g, 64 << 20).unwrap(), n)
}

fn assert_bands_close(a: &geoplumb::RasterChunk, b: &geoplumb::RasterChunk, tol: f64) {
    assert_eq!(a.width(), b.width());
    assert_eq!(a.height(), b.height());
    assert_eq!(a.bands.band_count(), b.bands.band_count());
    for (bi, (ba, bb)) in a.bands.bands().iter().zip(b.bands.bands()).enumerate() {
        let (ba, bb) = (ba.to_raster().unwrap(), bb.to_raster().unwrap());
        for (i, (x, y)) in ba.data().iter().zip(bb.data()).enumerate() {
            if x.is_nan() && y.is_nan() {
                continue;
            }
            assert!(
                (x - y).abs() < tol,
                "band {bi} pixel {i}: cog {x} vs memory {y}"
            );
        }
    }
}

#[tokio::test]
async fn base_level_matches_in_memory_source() {
    let (cog, cn) =
        engine_of(CogSrc::open(MemRange::new(cog_bytes(2)), ValueKind::Continuous, None).unwrap());
    let (mem, mn) = engine_of(mem_src());
    let req = WindowReq {
        bbox: window(20, 20, 340, 230),
        resolution: CELL,
        time: None,
    };
    let a = cog.pull(cn, req).await.unwrap().into_raster().unwrap();
    let b = mem.pull(mn, req).await.unwrap().into_raster().unwrap();
    assert_bands_close(&a, &b, 1e-12);
}

#[tokio::test]
async fn overview_pull_matches_and_fetches_less() {
    let src = CogSrc::open(MemRange::new(cog_bytes(2)), ValueKind::Continuous, None).unwrap();
    let (mem, mn) = engine_of(mem_src());
    let full = window(0, 0, W, H);

    let coarse = WindowReq {
        bbox: full,
        resolution: CELL * 2.0,
        time: None,
    };
    let a = src.read(&coarse).await.unwrap().into_raster().unwrap();
    let b = mem.pull(mn, coarse).await.unwrap().into_raster().unwrap();
    assert_bands_close(&a, &b, 1e-12);

    // the coarse read must come from the overview: reopen fresh so header
    // reads don't blur the comparison, then compare tile bytes fetched
    let base_bytes = tile_bytes_fetched(WindowReq {
        bbox: full,
        resolution: CELL,
        time: None,
    })
    .await;
    let coarse_bytes = tile_bytes_fetched(coarse).await;
    assert!(
        coarse_bytes * 3 < base_bytes,
        "coarse pull fetched {coarse_bytes} of base {base_bytes}, overview not used"
    );
}

async fn tile_bytes_fetched(req: WindowReq) -> usize {
    let mem_range = MemRange::new(cog_bytes(2));
    let fetched = mem_range.fetched.clone();
    let src = CogSrc::open(mem_range, ValueKind::Continuous, None).unwrap();
    let before = fetched.load(Ordering::SeqCst);
    src.read(&req).await.unwrap().into_raster().unwrap();
    fetched.load(Ordering::SeqCst) - before
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn concurrent_chunks_of_one_cog_interleave_their_reads() {
    let log = Arc::new(ReadLog::default());
    let src = Arc::new(
        CogSrc::open(
            GatedRange {
                data: cog_bytes(0),
                log: log.clone(),
            },
            ValueKind::Continuous,
            None,
        )
        .unwrap(),
    );
    log.armed.store(true, Ordering::SeqCst);

    // two tiles across each, on tile rows that do not meet
    let read = |bbox: Bbox| {
        let src = src.clone();
        tokio::spawn(async move {
            let req = WindowReq {
                bbox,
                resolution: CELL,
                time: None,
            };
            src.read(&req).await.unwrap()
        })
    };
    let first = read(window(0, 0, 128, 64));
    let second = read(window(256, 128, 384, 192));
    first.await.unwrap();
    second.await.unwrap();

    let readers = log.readers.lock().unwrap();
    let chunk_a = readers[0];
    let a_reads: Vec<usize> = (0..readers.len())
        .filter(|&i| readers[i] == chunk_a)
        .collect();
    let b_reads: Vec<usize> = (0..readers.len())
        .filter(|&i| readers[i] != chunk_a)
        .collect();
    assert_eq!(
        (a_reads.len(), b_reads.len()),
        (2, 2),
        "reads by chunk: {readers:?}"
    );
    // a lock around the reader runs one chunk's reads to the end before the other's first
    assert!(
        b_reads[0] < a_reads[a_reads.len() - 1] && a_reads[0] < b_reads[b_reads.len() - 1],
        "chunk reads did not interleave: {readers:?}"
    );
}

#[tokio::test]
async fn pull_coarser_than_pyramid_decimates() {
    // one overview (down to 2*CELL), request 4*CELL: read level 1, average 2x2
    let src = CogSrc::open(MemRange::new(cog_bytes(1)), ValueKind::Continuous, None).unwrap();
    let (mem, mn) = engine_of(mem_src());
    let req = WindowReq {
        bbox: window(0, 0, 400, 400),
        resolution: CELL * 4.0,
        time: None,
    };
    let a = src.read(&req).await.unwrap().into_raster().unwrap();
    let b = mem.pull(mn, req).await.unwrap().into_raster().unwrap();
    assert_eq!(a.width(), 100);
    // average-of-averages vs one flat average differ only in rounding
    assert_bands_close(&a, &b, 1e-9);
}

#[tokio::test]
async fn pull_far_coarser_than_pyramid_reduces_the_coarsest_overview() {
    // one overview at 2*CELL, so a 30 degree pixel spans 15000 overview pixels a side
    let src = CogSrc::open(MemRange::new(cog_bytes(1)), ValueKind::Continuous, None).unwrap();
    let req = WindowReq {
        bbox: Bbox::new(-180.0, -90.0, 180.0, 90.0),
        resolution: 30.0,
        time: None,
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!((chunk.width(), chunk.height()), (12, 6));
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();

    // the file lies in the pixel from 0 to 30 east and 30 to 60 north
    let holding_the_file = 12 + 6;
    let fixture = dem();
    let mean = fixture.data().iter().sum::<f64>() / fixture.data().len() as f64;
    let got = band.data()[holding_the_file];
    assert!((got - mean).abs() < 1e-6, "{got} vs fixture mean {mean}");
    for (i, value) in band.data().iter().enumerate() {
        if i != holding_the_file {
            assert!(value.is_nan(), "pixel {i} outside the file is {value}");
        }
    }
}

#[tokio::test]
async fn window_outside_the_file_pads_nan() {
    let src = CogSrc::open(MemRange::new(cog_bytes(0)), ValueKind::Continuous, None).unwrap();
    // 40 px west and north of the origin, 40 px inside
    let req = WindowReq {
        bbox: Bbox {
            min_x: ORIGIN_X - 40.0 * CELL,
            max_x: ORIGIN_X + 40.0 * CELL,
            max_y: ORIGIN_Y + 40.0 * CELL,
            min_y: ORIGIN_Y - 40.0 * CELL,
        },
        resolution: CELL,
        time: None,
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!(band.width(), 80);
    assert!(band.data()[0].is_nan(), "outside pixel not nan");
    assert!(band.data()[45 * 80 + 45].is_finite(), "inside pixel nan");
    let expected = dem().data()[5 * W + 5];
    assert!((band.data()[45 * 80 + 45] - expected).abs() < 1e-12);
}

#[tokio::test]
async fn overviews_sized_off_the_ladder_place_pixels_as_gdalwarp_does() {
    let file = std::fs::File::open(odd_overview_fixture::PATH).unwrap();
    let src = CogSrc::open(file, ValueKind::Continuous, None).unwrap();
    for (first_column, first_row) in odd_overview_fixture::FIRST_CELLS {
        let req = odd_overview_fixture::request(first_column, first_row);
        let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
        odd_overview_fixture::assert_matches_gdalwarp(&chunk, first_column, first_row);
    }
}

async fn range_handler(
    State(bytes): State<Arc<Vec<u8>>>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    let Some(range) = headers.get(header::RANGE) else {
        return (StatusCode::OK, bytes.as_slice().to_vec());
    };
    let spec = range.to_str().unwrap().trim_start_matches("bytes=");
    let (s, e) = spec.split_once('-').unwrap();
    let (s, e): (usize, usize) = (s.parse().unwrap(), e.parse().unwrap());
    (
        StatusCode::PARTIAL_CONTENT,
        bytes[s..=e.min(bytes.len() - 1)].to_vec(),
    )
}

async fn counting_handler(
    State((bytes, hits)): State<(Arc<Vec<u8>>, Arc<AtomicUsize>)>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    hits.fetch_add(1, Ordering::SeqCst);
    range_handler(State(bytes), headers).await
}

/// the process-wide range cache: a second reader on the same url issues
/// the same header and tile ranges and must be served from cache
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn identical_ranges_are_fetched_once_across_readers() {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route("/dem.tif", get(counting_handler))
        .with_state((Arc::new(cog_bytes(2)), hits.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let url = format!("http://{addr}/dem.tif");
    let u = url.clone();
    let src = tokio::task::spawn_blocking(move || {
        CogSrc::open(RemoteRange::new(u).unwrap(), ValueKind::Continuous, None)
    })
    .await
    .unwrap()
    .unwrap();
    let req = WindowReq {
        bbox: window(20, 20, 340, 230),
        resolution: CELL,
        time: None,
    };
    let a = src.read(&req).await.unwrap().into_raster().unwrap();
    let after_first = hits.load(Ordering::SeqCst);
    assert!(after_first > 0, "nothing was fetched at all");

    let src2 = tokio::task::spawn_blocking(move || {
        CogSrc::open(RemoteRange::new(url).unwrap(), ValueKind::Continuous, None)
    })
    .await
    .unwrap()
    .unwrap();
    let b = src2.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!(
        hits.load(Ordering::SeqCst),
        after_first,
        "cached ranges were re-fetched"
    );
    assert_bands_close(&a, &b, 1e-12);
}

async fn flaky_handler(
    State((bytes, hits)): State<(Arc<Vec<u8>>, Arc<AtomicUsize>)>,
    headers: HeaderMap,
) -> (StatusCode, Vec<u8>) {
    if hits.fetch_add(1, Ordering::SeqCst) < 2 {
        return (StatusCode::INTERNAL_SERVER_ERROR, Vec::new());
    }
    range_handler(State(bytes), headers).await
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_transport_retries_transient_faults() {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route("/dem.tif", get(flaky_handler))
        .with_state((Arc::new(cog_bytes(2)), hits.clone()));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let url = format!("http://{addr}/dem.tif");
    let src = tokio::task::spawn_blocking(move || {
        CogSrc::open(RemoteRange::new(url).unwrap(), ValueKind::Continuous, None)
    })
    .await
    .unwrap()
    .unwrap();
    let req = WindowReq {
        bbox: window(20, 20, 340, 230),
        resolution: CELL,
        time: None,
    };
    let a = src.read(&req).await.unwrap().into_raster().unwrap();
    let (mem, mn) = engine_of(mem_src());
    let b = mem.pull(mn, req).await.unwrap().into_raster().unwrap();
    assert_bands_close(&a, &b, 1e-12);
    assert!(hits.load(Ordering::SeqCst) > 2, "server never recovered");
}

async fn missing_handler(State(hits): State<Arc<AtomicUsize>>) -> StatusCode {
    hits.fetch_add(1, Ordering::SeqCst);
    StatusCode::NOT_FOUND
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_transport_does_not_retry_client_errors() {
    let hits = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new()
        .route("/dem.tif", get(missing_handler))
        .with_state(hits.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let url = format!("http://{addr}/dem.tif");
    let opened = tokio::task::spawn_blocking(move || {
        CogSrc::open(RemoteRange::new(url).unwrap(), ValueKind::Continuous, None)
    })
    .await
    .unwrap();
    assert!(opened.is_err());
    assert_eq!(hits.load(Ordering::SeqCst), 1, "404 must not retry");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn http_transport_feeds_the_engine() {
    let bytes = Arc::new(cog_bytes(2));
    let app = axum::Router::new()
        .route("/dem.tif", get(range_handler))
        .with_state(bytes);
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let url = format!("http://{addr}/dem.tif");
    let src = tokio::task::spawn_blocking(move || {
        CogSrc::open(RemoteRange::new(url).unwrap(), ValueKind::Continuous, None)
    })
    .await
    .unwrap()
    .unwrap();

    let mut g = Graph::new();
    let s = g.add_source(Box::new(src));
    let hs = g.add_transform(s, Box::new(Hillshade::new(315.0, 45.0)));
    let engine = Engine::new(g, 64 << 20).unwrap();

    let mut g = Graph::new();
    let s = g.add_source(Box::new(mem_src()));
    let mhs = g.add_transform(s, Box::new(Hillshade::new(315.0, 45.0)));
    let mem = Engine::new(g, 64 << 20).unwrap();

    let req = WindowReq {
        bbox: window(20, 20, 340, 230),
        resolution: CELL,
        time: None,
    };
    let a = engine.pull(hs, req).await.unwrap().into_raster().unwrap();
    let b = mem.pull(mhs, req).await.unwrap().into_raster().unwrap();
    assert_bands_close(&a, &b, 1e-9);
}

#[tokio::test]
async fn multi_band_matches_in_memory_at_base_and_overview() {
    let (cog, cn) =
        engine_of(CogSrc::open(MemRange::new(cog3_bytes(2)), ValueKind::Continuous, None).unwrap());
    let (mem, mn) = engine_of(mem_src3());
    for res in [CELL, CELL * 2.0] {
        let req = WindowReq {
            bbox: window(20, 20, 340, 230),
            resolution: res,
            time: None,
        };
        let a = cog.pull(cn, req).await.unwrap().into_raster().unwrap();
        let b = mem.pull(mn, req).await.unwrap().into_raster().unwrap();
        assert_eq!(a.bands.band_count(), BANDS, "bands dropped at {res}");
        assert_bands_close(&a, &b, 1e-9);
    }
}

#[test]
fn multi_band_caps_advertise_the_file_band_count() {
    let src = CogSrc::open(MemRange::new(cog3_bytes(2)), ValueKind::Continuous, None).unwrap();
    assert_eq!(src.bands(), BANDS as u16);
    let (engine, n) = engine_of(src);
    assert_eq!(engine.caps(n).raster().bands, BANDS as u16);
}

#[tokio::test]
async fn multi_band_pull_coarser_than_pyramid_decimates_every_band() {
    // one overview (down to 2*CELL), request 4*CELL: read level 1, average 2x2
    let src = CogSrc::open(MemRange::new(cog3_bytes(1)), ValueKind::Continuous, None).unwrap();
    let (mem, mn) = engine_of(mem_src3());
    let req = WindowReq {
        bbox: window(0, 0, 400, 400),
        resolution: CELL * 4.0,
        time: None,
    };
    let a = src.read(&req).await.unwrap().into_raster().unwrap();
    let b = mem.pull(mn, req).await.unwrap().into_raster().unwrap();
    assert_eq!(a.bands.band_count(), BANDS);
    assert_eq!(a.width(), 100);
    assert_bands_close(&a, &b, 1e-9);
}

#[tokio::test]
async fn multi_band_window_outside_the_file_pads_every_band() {
    let src = CogSrc::open(MemRange::new(cog3_bytes(0)), ValueKind::Continuous, None).unwrap();
    let req = WindowReq {
        bbox: Bbox {
            min_x: ORIGIN_X - 40.0 * CELL,
            max_x: ORIGIN_X + 40.0 * CELL,
            max_y: ORIGIN_Y + 40.0 * CELL,
            min_y: ORIGIN_Y - 40.0 * CELL,
        },
        resolution: CELL,
        time: None,
    };
    let chunk = src.read(&req).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), BANDS);
    for (bi, band) in chunk.bands.bands().iter().enumerate() {
        let band = band.to_raster().unwrap();
        assert_eq!(band.width(), 80);
        assert!(band.data()[0].is_nan(), "band {bi} outside pixel not nan");
        let got = band.data()[45 * 80 + 45];
        let expected = plane(bi).data()[5 * W + 5];
        assert!(
            (got - expected).abs() < 1e-12,
            "band {bi}: {got} vs {expected}"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn multi_band_over_the_http_transport() {
    let app = axum::Router::new()
        .route("/rgb.tif", get(range_handler))
        .with_state(Arc::new(cog3_bytes(2)));
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let url = format!("http://{addr}/rgb.tif");
    let src = tokio::task::spawn_blocking(move || {
        CogSrc::open(RemoteRange::new(url).unwrap(), ValueKind::Continuous, None)
    })
    .await
    .unwrap()
    .unwrap();
    assert_eq!(src.bands(), BANDS as u16);
    let req = WindowReq {
        bbox: window(20, 20, 340, 230),
        resolution: CELL,
        time: None,
    };
    let a = src.read(&req).await.unwrap().into_raster().unwrap();
    let (mem, mn) = engine_of(mem_src3());
    let b = mem.pull(mn, req).await.unwrap().into_raster().unwrap();
    assert_bands_close(&a, &b, 1e-12);
}

/// reproject samples band by band, so a multi-band chunk keeps its bands
/// and each one carries its own values through the crs change
#[tokio::test]
async fn reproject_keeps_every_band() {
    let mut g = Graph::new();
    let s = g.add_source(Box::new(
        CogSrc::open(MemRange::new(cog3_bytes(2)), ValueKind::Continuous, None).unwrap(),
    ));
    let rp = g.add_transform(s, Box::new(Reproject::new(Crs::web_mercator())));
    let engine = Engine::new(g, 64 << 20).unwrap();

    let grid = engine.grid(rp);
    let res = grid.base_resolution;
    let (cx, cy) = (
        779236.0_f64, // lon 7.0 in web mercator, roughly
        5937000.0_f64,
    );
    let req = WindowReq {
        bbox: Bbox {
            min_x: cx,
            max_x: cx + 100.0 * res,
            max_y: cy,
            min_y: cy - 100.0 * res,
        },
        resolution: res,
        time: None,
    };
    let chunk = engine.pull(rp, req).await.unwrap().into_raster().unwrap();
    assert_eq!(chunk.bands.band_count(), BANDS);
    let b0 = chunk.bands.band(0).unwrap().to_raster().unwrap();
    let b0 = b0.data();
    for (bi, band) in chunk.bands.bands().iter().enumerate().skip(1) {
        let band = band.to_raster().unwrap();
        let mut compared = 0;
        for (a, b) in b0.iter().zip(band.data()) {
            if a.is_finite() && b.is_finite() {
                // band bi is band 0 scaled by bi+1, preserved by a linear resample
                assert!(
                    (b - a * (bi as f64 + 1.0)).abs() < 1e-6,
                    "band {bi}: {b} vs {a}"
                );
                compared += 1;
            }
        }
        assert!(compared > 100, "band {bi} had no overlapping finite pixels");
    }
}

#[test]
fn non_square_pixels_fail_at_open_instead_of_resampling() {
    let mut buf = std::io::Cursor::new(Vec::new());
    let tall = CogParams {
        pixel_height: CELL * 2.0,
        ..params(0)
    };
    write_cog(&dem(), &tall, &mut buf).unwrap();
    let err = CogSrc::open(MemRange::new(buf.into_inner()), ValueKind::Continuous, None)
        .err()
        .unwrap()
        .to_string();
    assert!(err.contains("not square"), "{err}");
}

#[tokio::test]
async fn a_local_cog_takes_its_crs_and_nodata_from_the_aux_xml_beside_it() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("dem.tif");
    let mut buf = std::io::Cursor::new(Vec::new());
    // gdal takes a GDAL_NODATA tag in the tiff before the .aux.xml nodata, so the file has none
    let without_nodata = CogParams {
        nodata: None,
        ..params(0)
    };
    write_cog(&dem(), &without_nodata, &mut buf).unwrap();
    std::fs::write(&path, buf.into_inner()).unwrap();
    let corner = dem().data()[0];
    // gdal writes the SRS and band nodata it cannot store in the tiff into the .aux.xml
    std::fs::write(
        directory.path().join("dem.tif.aux.xml"),
        format!(
            "<PAMDataset>\n  <SRS>EPSG:4258</SRS>\n  <PAMRasterBand band=\"1\">\n    \
             <NoDataValue>{corner:?}</NoDataValue>\n  </PAMRasterBand>\n</PAMDataset>\n"
        ),
    )
    .unwrap();
    let (engine, node) = engine_of(CogSrc::open_file(&path, ValueKind::Continuous, None).unwrap());
    let chunk = engine
        .pull(
            node,
            WindowReq {
                bbox: window(0, 0, 2, 1),
                resolution: CELL,
                time: None,
            },
        )
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    assert_eq!(chunk.crs, Crs::parse("EPSG:4258").unwrap());
    let values = chunk.bands.bands()[0].to_raster().unwrap();
    assert!(values.data()[0].is_nan(), "{:?}", values.data());
    assert_eq!(values.data()[1], dem().data()[1]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_copy_of_a_cog_without_a_crs_names_none() {
    let mut bytes = cog_bytes(0);
    // a GeoKeyDirectory starts with versions 1, 1 and 0 and its key count, and count 0 leaves the file without a crs
    let directory = [1u16, 1, 0].map(u16::to_le_bytes).concat();
    let keys = params(0).geo_keys.keys.len() as u16 + 1;
    let start = bytes
        .windows(8)
        .position(|window| window[..6] == directory && window[6..] == keys.to_le_bytes())
        .expect("a GeoKeyDirectory");
    bytes[start + 6..start + 8].copy_from_slice(&0u16.to_le_bytes());

    let source = CogSrc::open(MemRange::new(bytes), ValueKind::Continuous, None).unwrap();
    let (engine, node) = engine_of(source);
    assert_eq!(engine.caps(node).crs().to_string(), "none");
    let grid = ExportGrid {
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_size: CELL,
        cols: W,
        rows: H,
    };
    let written = write_geotiff(
        Arc::new(engine),
        node,
        grid,
        None,
        TiffOptions::DEFLATE_COG,
        std::io::Cursor::new(Vec::new()),
    )
    .await
    .unwrap();
    assert!(written.aux_xml.is_none());
    let copy = CogReader::open(written.tiff.get_ref().as_slice()).unwrap();
    // terrano adds GTRasterTypeGeoKey, 1025, to every file, and no other key says anything about a crs
    let crs_keys = copy.geo_keys().keys.iter().filter(|key| key.id != 1025);
    assert_eq!(crs_keys.count(), 0, "{:?}", copy.geo_keys());
}

const WIDE_COLUMNS: usize = 8192;
const WIDE_ROWS: usize = 2304;
const WIDE_TILE: usize = 256;

fn tiff_without_overviews() -> Vec<u8> {
    // the tiles of one row share one block, which holds 10 plus the number of the tile row
    let tile_rows = WIDE_ROWS / WIDE_TILE;
    let block_bytes = WIDE_TILE * WIDE_TILE;
    // tiff field types: 3 is a u16, 4 a u32 and 12 an f64
    let longs = |values: Vec<u32>| {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        (4u16, values.len(), bytes)
    };
    let shorts = |values: &[u16]| {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        (3u16, values.len(), bytes)
    };
    let doubles = |values: &[f64]| {
        let bytes: Vec<u8> = values.iter().flat_map(|v| v.to_le_bytes()).collect();
        (12u16, values.len(), bytes)
    };
    let tiles: Vec<usize> = (0..tile_rows)
        .flat_map(|row| std::iter::repeat_n(row, WIDE_COLUMNS / WIDE_TILE))
        .collect();
    const FIRST_BLOCK: usize = 4096;
    let offsets = tiles
        .iter()
        .map(|row| (FIRST_BLOCK + row * block_bytes) as u32)
        .collect();
    let cell = 1.0 / 1024.0;
    let geo_keys = [1, 1, 0, 3, 1024, 0, 1, 2, 1025, 0, 1, 1, 2048, 0, 1, 4326];
    let entries = [
        (256u16, longs(vec![WIDE_COLUMNS as u32])),
        (257, longs(vec![WIDE_ROWS as u32])),
        (258, shorts(&[8])),
        (259, shorts(&[1])),
        (262, shorts(&[1])),
        (277, shorts(&[1])),
        (322, longs(vec![WIDE_TILE as u32])),
        (323, longs(vec![WIDE_TILE as u32])),
        (324, longs(offsets)),
        (325, longs(vec![block_bytes as u32; tiles.len()])),
        (339, shorts(&[1])),
        (33550, doubles(&[cell, cell, 0.0])),
        (33922, doubles(&[0.0, 0.0, 0.0, 0.0, 45.0, 0.0])),
        (34735, shorts(&geo_keys)),
    ];

    let mut file = b"II".to_vec();
    file.extend(42u16.to_le_bytes());
    file.extend(8u32.to_le_bytes());
    file.extend((entries.len() as u16).to_le_bytes());
    let mut values_at = file.len() + 12 * entries.len() + 4;
    let mut long_values: Vec<u8> = Vec::new();
    for (tag, (kind, count, bytes)) in &entries {
        file.extend(tag.to_le_bytes());
        file.extend(kind.to_le_bytes());
        file.extend((*count as u32).to_le_bytes());
        if bytes.len() <= 4 {
            let mut inline = bytes.clone();
            inline.resize(4, 0);
            file.extend(inline);
            continue;
        }
        file.extend((values_at as u32).to_le_bytes());
        values_at += bytes.len();
        long_values.extend(bytes);
    }
    file.extend(0u32.to_le_bytes());
    file.extend(long_values);
    assert!(file.len() <= FIRST_BLOCK);
    file.resize(FIRST_BLOCK, 0);
    for row in 0..tile_rows {
        file.resize(file.len() + block_bytes, 10 + row as u8);
    }
    file
}

struct LargestRead {
    data: Vec<u8>,
    largest: Arc<AtomicUsize>,
}

impl RangeRead for LargestRead {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>, terrano_core::Error> {
        self.data.as_slice().read_range(offset, len)
    }

    fn read_ranges(&self, ranges: &[(u64, u64)]) -> Result<Vec<Vec<u8>>, terrano_core::Error> {
        let bytes: u64 = ranges.iter().map(|(_, len)| len).sum();
        self.largest.fetch_max(bytes as usize, Ordering::SeqCst);
        ranges
            .iter()
            .map(|(offset, len)| self.read_range(*offset, *len))
            .collect()
    }
}

#[tokio::test]
async fn a_zoomed_out_read_of_a_file_without_overviews_takes_16_million_cells_at_a_time() {
    let largest = Arc::new(AtomicUsize::new(0));
    let range = LargestRead {
        data: tiff_without_overviews(),
        largest: largest.clone(),
    };
    let source = CogSrc::open(range, ValueKind::Continuous, None).unwrap();
    // 256 by 72 pixels of 32 by 32 cells each, so 8 pixel rows lie in each tile row
    let request = WindowReq {
        bbox: Bbox::new(0.0, 42.75, 8.0, 45.0),
        resolution: 1.0 / 32.0,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!((band.width(), band.height()), (256, 72));
    for (index, value) in band.data().iter().enumerate() {
        let row = index / 256;
        assert_eq!(*value, (10 + row / 8) as f64, "pixel row {row}");
    }
    assert_eq!(largest.load(Ordering::SeqCst), 16 * 1024 * 1024);
}

#[tokio::test]
async fn nodata_only_the_layer_declares_is_not_read_from_an_averaged_overview() {
    let side = 8;
    let nodata = -9999.0;
    let cog = |file_nodata: Option<f64>| {
        // write_cog averages overviews over the cells that are not nan, and stores nan as the file's nodata
        let absent = file_nodata.map_or(nodata, |_| f64::NAN);
        let columns = (0..side * side).map(|cell| cell % side);
        let cells = columns.map(|column| if column < 3 { absent } else { 10.0 });
        let raster = Raster::from_vec(side, side, cells.collect(), 1.0, f64::NAN).unwrap();
        let params = CogParams {
            tile_width: 16,
            tile_height: 16,
            overview_levels: 1,
            geo_keys: GeoKeyDirectory::geographic(4326),
            origin_x: 0.0,
            origin_y: 8.0,
            pixel_width: 1.0,
            pixel_height: 1.0,
            compression: Compression::None,
            nodata: file_nodata.map(Nodata::F64),
            ..CogParams::default()
        };
        let mut bytes = std::io::Cursor::new(Vec::new());
        write_cog(&raster, &params, &mut bytes).unwrap();
        MemRange::new(bytes.into_inner())
    };
    let request = WindowReq {
        bbox: Bbox::new(0.0, 0.0, 8.0, 8.0),
        resolution: 2.0,
        time: None,
    };
    for file_nodata in [None, Some(nodata)] {
        let source = CogSrc::open(cog(file_nodata), ValueKind::Continuous, Some(nodata)).unwrap();
        let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
        let band = chunk.bands.band(0).unwrap().to_raster().unwrap();
        let row: Vec<f64> = band.data()[..4].to_vec();
        assert!(row[0].is_nan(), "{file_nodata:?}: {row:?}");
        assert_eq!(row[1..], [10.0; 3], "{file_nodata:?}");
    }
}
