mod hosted_file;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};

use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::{CogSrc, LiveSource, OpenedSource, RemoteRange, file_stamp};
use geoplumb::{Bbox, Engine, Graph, NodeId, WindowReq};
use hosted_file::{HostedFile, host};
use terrano_core::{BandedRaster, CogParams, GeoKeyDirectory, Raster, write_cog_bands};

const SIDE: usize = 64;
const CELL: f64 = 0.001;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

fn constant_cog(value: f64, bands: usize) -> Vec<u8> {
    let band = || Raster::from_vec(SIDE, SIDE, vec![value; SIDE * SIDE], CELL, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 32,
        tile_height: 32,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_width: CELL,
        pixel_height: CELL,
        ..CogParams::default()
    };
    let mut bytes = Vec::new();
    let raster = BandedRaster::new((0..bands).map(|_| band()).collect()).unwrap();
    write_cog_bands(&raster, &params, &mut std::io::Cursor::new(&mut bytes)).unwrap();
    bytes
}

fn write_constant(path: &Path, value: f64, bands: usize) {
    let staged = path.with_extension("staged");
    std::fs::write(&staged, constant_cog(value, bands)).unwrap();
    // reloads that read a file in the middle of a write get half a cog
    std::fs::rename(&staged, path).unwrap();
}

fn live_cog(path: PathBuf) -> LiveSource {
    let watched = path.clone();
    LiveSource::open(
        move || Ok(file_stamp(&watched)),
        move || {
            let file =
                std::fs::File::open(&path).map_err(|e| geoplumb::Error::Source(e.to_string()))?;
            let source = CogSrc::open(file, ValueKind::Continuous, None)?;
            Ok(OpenedSource {
                extent: source.extent(),
                source: Box::new(source),
            })
        },
    )
    .unwrap()
}

fn engine(path: PathBuf) -> (Engine, NodeId) {
    let mut g = Graph::new();
    let node = g.add_source(Box::new(live_cog(path)));
    (Engine::new(g, 64 << 20).unwrap(), node)
}

fn request_at_pixel(column: usize, row: usize) -> WindowReq {
    let (min_x, max_y) = (
        ORIGIN_X + column as f64 * CELL,
        ORIGIN_Y - row as f64 * CELL,
    );
    WindowReq {
        bbox: Bbox {
            min_x,
            max_x: min_x + 16.0 * CELL,
            max_y,
            min_y: max_y - 16.0 * CELL,
        },
        resolution: CELL,
        time: None,
    }
}

async fn first_value(engine: &Engine, node: NodeId) -> f64 {
    let chunk = engine.pull(node, request_at_pixel(0, 0)).await.unwrap();
    chunk
        .raster()
        .unwrap()
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .data()[0]
}

#[tokio::test]
async fn a_live_cog_serves_the_rewritten_file_after_a_refresh() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("radar.tif");
    write_constant(&path, 1.0, 1);
    let (engine, node) = engine(path.clone());
    assert_eq!(first_value(&engine, node).await, 1.0);

    engine.refresh_sources().await.unwrap();
    write_constant(&path, 2.0, 1);
    assert_eq!(
        first_value(&engine, node).await,
        1.0,
        "served from the cache"
    );
    engine.refresh_sources().await.unwrap();
    assert_eq!(first_value(&engine, node).await, 2.0);
}

#[tokio::test]
async fn a_rewrite_with_another_band_count_is_refused_and_the_old_file_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("radar.tif");
    write_constant(&path, 1.0, 1);
    let (engine, node) = engine(path.clone());
    write_constant(&path, 2.0, 2);
    let error = engine.refresh_sources().await.unwrap_err();
    assert!(error.to_string().contains("other caps"), "{error}");
    assert_eq!(first_value(&engine, node).await, 1.0);
}

async fn read_error_after_replacing(first: HostedFile, replacement: HostedFile) -> String {
    let hosted = Arc::new(RwLock::new(first));
    let url = host(hosted.clone()).await;
    // tokio panics when RemoteRange blocks on its runtime from inside this one
    let source = tokio::task::spawn_blocking(move || {
        CogSrc::open(RemoteRange::pinned(url)?, ValueKind::Continuous, None)
    })
    .await
    .unwrap()
    .unwrap();
    source.read(&request_at_pixel(0, 0)).await.unwrap();
    *hosted.write().unwrap() = replacement;
    source
        .read(&request_at_pixel(32, 32))
        .await
        .unwrap_err()
        .to_string()
}

fn hosted(value: f64, bands: usize, etag: &str, honors_if_match: bool) -> HostedFile {
    HostedFile {
        bytes: constant_cog(value, bands),
        etag: etag.into(),
        honors_if_match,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_url_read_fails_once_the_file_is_replaced() {
    let error = read_error_after_replacing(
        hosted(1.0, 1, "\"first\"", true),
        hosted(2.0, 1, "\"second\"", true),
    )
    .await;
    assert!(
        error.contains("changed since it was opened (status 412"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_url_read_fails_on_a_server_that_ignores_if_match() {
    let error = read_error_after_replacing(
        hosted(1.0, 1, "\"first\"", false),
        hosted(2.0, 1, "\"second\"", false),
    )
    .await;
    assert!(
        error.contains("changed since it was opened, etag"),
        "{error}"
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pinned_url_read_fails_when_the_size_changes_under_the_same_etag() {
    let error = read_error_after_replacing(
        hosted(1.0, 1, "\"same\"", true),
        hosted(2.0, 2, "\"same\"", true),
    )
    .await;
    assert!(
        error.contains("changed since it was opened, the file is"),
        "{error}"
    );
}
