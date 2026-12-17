mod hosted_file;

use std::path::{Path, PathBuf};
use std::sync::{Arc, RwLock};
use std::time::{Duration, UNIX_EPOCH};

use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::{CogSrc, LiveSource, OpenedSource, RemoteRange, file_stamp};
use geoplumb::{Bbox, Engine, Graph, NodeId, WindowReq};
use hosted_file::{HostedFile, host};
use terrano_core::{BandedRaster, CogParams, GeoKeyDirectory, Raster, write_cog, write_cog_bands};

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
        .unwrap()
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

async fn value_through_disk_cache(
    source: impl Source + 'static,
    disk: &Path,
    resolution: f64,
) -> f64 {
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(source));
    let engine = Engine::with_disk_cache(graph, 64 << 20, disk, 64 << 20).unwrap();
    let window = WindowReq {
        resolution,
        ..request_at_pixel(0, 0)
    };
    let chunk = engine.pull(node, window).await.unwrap();
    let first_band = chunk.raster().unwrap().bands.band(0).unwrap();
    first_band.to_raster().unwrap().data()[0]
}

fn write_modified_at(path: &Path, bytes: Vec<u8>, seconds: u64) {
    std::fs::write(path, bytes).unwrap();
    let file = std::fs::File::options().write(true).open(path).unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
        .unwrap();
}

fn open_local(path: &Path) -> CogSrc<std::fs::File> {
    CogSrc::open_file(path, ValueKind::Continuous, None).unwrap()
}

#[tokio::test]
async fn two_cogs_of_one_layout_keep_their_values_in_one_disk_cache() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let (first, second) = (dir.path().join("2024.tif"), dir.path().join("2025.tif"));
    assert_eq!(constant_cog(1.0, 1).len(), constant_cog(2.0, 1).len());
    write_modified_at(&first, constant_cog(1.0, 1), 1_000);
    write_modified_at(&second, constant_cog(2.0, 1), 1_000);

    for (path, value) in [(&first, 1.0), (&second, 2.0), (&first, 1.0)] {
        let served = value_through_disk_cache(open_local(path), &disk, CELL).await;
        assert_eq!(served, value, "{}", path.display());
    }
    assert_eq!(std::fs::read_dir(&disk).unwrap().count(), 2);
}

#[tokio::test]
async fn a_cog_rewritten_in_place_is_read_again_by_the_next_engine() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let path = dir.path().join("dem.tif");
    for (value, seconds) in [(1.0, 1_000), (2.0, 2_000)] {
        write_modified_at(&path, constant_cog(value, 1), seconds);
        let served = value_through_disk_cache(open_local(&path), &disk, CELL).await;
        assert_eq!(served, value);
    }
}

fn cog_without_overviews(value: f64, side: usize, cell: f64) -> Vec<u8> {
    let raster = Raster::from_vec(side, side, vec![value; side * side], cell, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 32,
        tile_height: 32,
        overview_levels: 0,
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_width: cell,
        pixel_height: cell,
        ..CogParams::default()
    };
    let mut bytes = Vec::new();
    write_cog(&raster, &params, &mut std::io::Cursor::new(&mut bytes)).unwrap();
    bytes
}

#[tokio::test]
async fn a_rewritten_ovr_beside_a_cog_is_read_again_by_the_next_engine() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let path = dir.path().join("dem.tif");
    let overviews = dir.path().join("dem.tif.ovr");
    write_modified_at(&path, cog_without_overviews(1.0, SIDE, CELL), 1_000);
    for (value, seconds) in [(2.0, 1_000), (3.0, 2_000)] {
        let halved = cog_without_overviews(value, SIDE / 2, 2.0 * CELL);
        write_modified_at(&overviews, halved, seconds);
        let served = value_through_disk_cache(open_local(&path), &disk, 2.0 * CELL).await;
        assert_eq!(served, value);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cog_replaced_at_its_url_is_read_again_by_the_next_engine() {
    let dir = tempfile::tempdir().unwrap();
    let file = Arc::new(RwLock::new(hosted(1.0, 1, "\"first\"", true)));
    let url = host(file.clone()).await;
    for (value, etag) in [(1.0, "\"first\""), (2.0, "\"second\"")] {
        *file.write().unwrap() = hosted(value, 1, etag, true);
        let url = url.clone();
        // tokio panics when RemoteRange blocks on its runtime from inside this one
        let source = tokio::task::spawn_blocking(move || {
            CogSrc::open_url_cells(&url, ValueKind::Continuous, None)?.square_cells()
        })
        .await
        .unwrap()
        .unwrap();
        let served = value_through_disk_cache(source, dir.path(), CELL).await;
        assert_eq!(served, value);
    }
}

#[tokio::test]
async fn a_rewrite_with_another_extent_is_refused_and_the_old_file_kept() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("radar.tif");
    let replace = |value: f64, side: usize| {
        let staged = path.with_extension("staged");
        std::fs::write(&staged, cog_without_overviews(value, side, CELL)).unwrap();
        std::fs::rename(&staged, &path).unwrap();
    };
    replace(1.0, SIDE);
    let (engine, node) = engine(path.clone());
    replace(2.0, 2 * SIDE);
    let error = engine.refresh_sources().await.unwrap_err();
    assert!(error.to_string().contains("another extent"), "{error}");
    assert_eq!(first_value(&engine, node).await, 1.0);
}
