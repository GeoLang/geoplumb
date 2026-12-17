#![cfg(feature = "jp2")]

use std::path::{Path, PathBuf};

use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::element::Source;
use geoplumb::elements::{Jp2Dataset, Jp2Level, Jp2Src};
use geoplumb::{Bbox, Crs, Engine, Graph, RasterChunk, WindowReq};
use terrano_core::{CogReader, GeoTiffMetadata, Raster};

fn fixture(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/jp2_fixture")
        .join(name)
}

fn geotiff(name: &str) -> (Vec<Raster>, GeoTiffMetadata) {
    let reader = CogReader::open(std::fs::File::open(fixture(name)).unwrap()).unwrap();
    let base = &reader.levels()[0];
    let bands = reader
        .read_window_bands(0, 0, 0, base.width, base.height)
        .unwrap();
    (bands.into_bands(), reader.meta().unwrap().clone())
}

async fn read_whole(source: &Jp2Src, resolution: f64) -> RasterChunk {
    let request = WindowReq {
        bbox: source.extent().unwrap(),
        resolution,
        time: None,
    };
    source.read(&request).await.unwrap().into_raster().unwrap()
}

fn assert_same_cells(chunk: &RasterChunk, expected: &[Raster]) {
    assert_eq!(chunk.bands.band_count(), expected.len());
    for (ours, theirs) in chunk
        .bands
        .clone()
        .into_rasters()
        .unwrap()
        .iter()
        .zip(expected)
    {
        assert_eq!(
            (ours.width(), ours.height()),
            (theirs.width(), theirs.height())
        );
        let differing: Vec<(usize, f64, f64)> = ours
            .data()
            .iter()
            .zip(theirs.data())
            .enumerate()
            .filter(|(_, (a, b))| a != b && !(a.is_nan() && b.is_nan()))
            .map(|(at, (a, b))| (at, *a, *b))
            .collect();
        assert!(
            differing.is_empty(),
            "{} cells differ, the first at (cell, ours, theirs) {:?}",
            differing.len(),
            &differing[..differing.len().min(5)]
        );
    }
}

#[tokio::test]
async fn a_lossless_tiled_file_reads_as_the_geotiff_it_was_written_from() {
    let source = Jp2Src::open(&fixture("elevation.jp2"), ValueKind::Continuous).unwrap();
    let (expected, meta) = geotiff("elevation.tif");
    let grid = source.grid();
    assert_eq!(
        (grid.origin_x, grid.origin_y, grid.base_resolution),
        (meta.origin_x, meta.origin_y, meta.pixel_width)
    );
    let chunk = read_whole(&source, 30.0).await;
    assert_eq!(chunk.crs, Crs::from_epsg(32632).unwrap());
    // the nodata comes from the .aux.xml gdal writes beside the file
    assert_eq!(
        Dtype::of(chunk.bands.band(0).unwrap()),
        Dtype::I16 {
            nodata: Some(-32768)
        }
    );
    assert_same_cells(&chunk, &expected);
}

#[tokio::test]
async fn a_coarser_pull_reads_the_resolution_level_gdal_reads_as_an_overview() {
    let dataset = Jp2Dataset::read(&fixture("elevation.jp2")).unwrap();
    assert_eq!(
        dataset.overviews,
        [
            Jp2Level {
                columns: 150,
                rows: 100
            },
            Jp2Level {
                columns: 75,
                rows: 50
            },
        ]
    );
    let source = Jp2Src::open(&fixture("elevation.jp2"), ValueKind::Continuous).unwrap();
    let (expected, _) = geotiff("elevation-overview-1.tif");
    assert_same_cells(&read_whole(&source, 60.0).await, &expected);
}

#[tokio::test]
async fn an_engine_pull_of_an_overview_reads_chunks_of_one_tile_at_that_level() {
    let mut graph = Graph::new();
    let source = Jp2Src::open(&fixture("elevation.jp2"), ValueKind::Continuous).unwrap();
    let extent = source.extent().unwrap();
    let node = graph.add_source(Box::new(source));
    let engine = Engine::new(graph, 0).unwrap();
    let grid = *engine.grid(node);
    // the fixture's 128 pixel tiles are 64 pixels wide at overview 1
    assert_eq!(grid.chunk_ground_size(1), 64.0 * grid.resolution_at(1));
    let request = WindowReq {
        bbox: extent,
        resolution: 60.0,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let (expected, _) = geotiff("elevation-overview-1.tif");
    assert_same_cells(&chunk.into_raster().unwrap(), &expected);
}

#[tokio::test]
async fn engine_pulls_of_a_window_read_as_the_geotiff_with_and_without_cached_chunks() {
    let mut graph = Graph::new();
    let source = Jp2Src::open(&fixture("elevation.jp2"), ValueKind::Continuous).unwrap();
    let node = graph.add_source(Box::new(source));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let grid = *engine.grid(node);
    let (expected, _) = geotiff("elevation.tif");
    // columns 10 to 290 and rows 0 to 195 hold the whole 128 pixel chunk in column 1 and row 0, and parts of the rest
    let (first_column, first_row, columns, rows) = (10, 0, 280, 195);
    let pixel = grid.base_resolution;
    let request = WindowReq {
        bbox: Bbox::new(
            grid.origin_x + first_column as f64 * pixel,
            grid.origin_y - (first_row + rows) as f64 * pixel,
            grid.origin_x + (first_column + columns) as f64 * pixel,
            grid.origin_y - first_row as f64 * pixel,
        ),
        resolution: pixel,
        time: None,
    };
    for pull in ["uncached", "cached"] {
        let chunk = engine
            .pull(node, request)
            .await
            .unwrap()
            .into_raster()
            .unwrap();
        let ours = &chunk.bands.clone().into_rasters().unwrap()[0];
        assert_eq!(
            (ours.width(), ours.height()),
            (columns, rows),
            "{pull} pull"
        );
        let differing = (0..rows)
            .flat_map(|row| (0..columns).map(move |column| (row, column)))
            .filter(|&(row, column)| {
                let ours = ours.get(row, column).unwrap();
                let theirs = expected[0]
                    .get(first_row + row, first_column + column)
                    .unwrap();
                ours != theirs && !(ours.is_nan() && theirs.is_nan())
            })
            .count();
        assert_eq!(differing, 0, "{pull} pull");
    }
    assert!(engine.system_bytes() > 0, "the whole chunk is cached");
}

#[tokio::test]
async fn a_codestream_takes_its_georeferencing_from_the_aux_xml() {
    let codestream = Jp2Dataset::read(&fixture("elevation.j2k")).unwrap();
    let boxed = Jp2Dataset::read(&fixture("elevation.jp2")).unwrap();
    assert_eq!(codestream.crs, boxed.crs);
    assert_eq!(
        (
            codestream.origin_x,
            codestream.origin_y,
            codestream.pixel_size
        ),
        (boxed.origin_x, boxed.origin_y, boxed.pixel_size)
    );
    let source = Jp2Src::open(&fixture("elevation.j2k"), ValueKind::Continuous).unwrap();
    assert_same_cells(
        &read_whole(&source, 30.0).await,
        &geotiff("elevation.tif").0,
    );
}

#[tokio::test]
async fn a_gml_grid_in_latitude_longitude_order_places_the_image_as_gdal_does() {
    let source = Jp2Src::open(&fixture("lonlat-gml.jp2"), ValueKind::Continuous).unwrap();
    let grid = source.grid();
    assert!((grid.origin_x - 7.0).abs() < 1e-12);
    assert!((grid.origin_y - 47.0).abs() < 1e-12);
    assert!((grid.base_resolution - 0.001).abs() < 1e-15);
    let chunk = read_whole(&source, grid.base_resolution).await;
    assert_eq!(chunk.crs, Crs::wgs84());
    assert_same_cells(&chunk, &geotiff("lonlat.tif").0);
}

#[tokio::test]
async fn a_paletted_file_serves_its_indices_and_colours() {
    let source = Jp2Src::open(&fixture("classes.jp2"), ValueKind::Categorical).unwrap();
    let reader = CogReader::open(std::fs::File::open(fixture("classes.tif")).unwrap()).unwrap();
    assert!(source.palette().is_some());
    assert_eq!(source.palette().as_deref(), reader.levels()[0].palette());
    let chunk = read_whole(&source, source.grid().base_resolution).await;
    assert_same_cells(&chunk, &geotiff("classes.tif").0);
}
