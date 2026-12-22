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

fn copy_with_aux_xml(directory: &Path, name: &str, bytes: &[u8]) -> PathBuf {
    let aux_xml = format!("{name}.aux.xml");
    std::fs::copy(fixture(&aux_xml), directory.join(&aux_xml)).unwrap();
    let path = directory.join(name);
    std::fs::write(&path, bytes).unwrap();
    path
}

async fn try_read_whole(path: &Path) -> geoplumb::Result<()> {
    let source = Jp2Src::open(path, ValueKind::Continuous)?;
    let request = WindowReq {
        bbox: source.extent().unwrap(),
        resolution: source.grid().base_resolution,
        time: None,
    };
    source.read(&request).await.map(|_| ())
}

#[tokio::test]
async fn a_file_cut_short_anywhere_fails() {
    const END_OF_CODESTREAM_MARKER_BYTES: usize = 2;
    let directory = tempfile::tempdir().unwrap();
    for name in ["elevation.jp2", "elevation.j2k"] {
        let bytes = std::fs::read(fixture(name)).unwrap();
        let sampled = (0..bytes.len() - END_OF_CODESTREAM_MARKER_BYTES).step_by(211);
        let tile_part_starts = bytes
            .windows(4)
            .enumerate()
            .filter(|(_, window)| *window == [0xff, 0x90, 0x00, 0x0a])
            .map(|(offset, _)| offset);
        for length in sampled.chain(tile_part_starts) {
            let path = copy_with_aux_xml(directory.path(), name, &bytes[..length]);
            assert!(
                try_read_whole(&path).await.is_err(),
                "{name} cut to {length} of {} bytes reads",
                bytes.len()
            );
        }
    }
}

#[tokio::test]
async fn a_window_reads_its_tiles_alone() {
    let mut bytes = std::fs::read(fixture("elevation.jp2")).unwrap();
    let last_tile_part = bytes
        .windows(4)
        .rposition(|window| window == [0xff, 0x90, 0x00, 0x0a])
        .unwrap();
    let end = bytes.len() - 2;
    bytes[last_tile_part + 14..end].fill(0xff);
    let directory = tempfile::tempdir().unwrap();
    let path = copy_with_aux_xml(directory.path(), "elevation.jp2", &bytes);
    let source = Jp2Src::open(&path, ValueKind::Continuous).unwrap();
    let grid = source.grid();
    let (columns, rows) = (100, 90);
    let request = WindowReq {
        bbox: Bbox::new(
            grid.origin_x,
            grid.origin_y - rows as f64 * grid.base_resolution,
            grid.origin_x + columns as f64 * grid.base_resolution,
            grid.origin_y,
        ),
        resolution: grid.base_resolution,
        time: None,
    };
    let chunk = source.read(&request).await.unwrap().into_raster().unwrap();
    let ours = &chunk.bands.into_rasters().unwrap()[0];
    let (expected, _) = geotiff("elevation.tif");
    for (row, column) in (0..rows).flat_map(|row| (0..columns).map(move |column| (row, column))) {
        let ours = ours.get(row, column).unwrap();
        let theirs = expected[0].get(row, column).unwrap();
        assert!(
            ours == theirs || (ours.is_nan() && theirs.is_nan()),
            "row {row} column {column}: {ours} against {theirs}"
        );
    }
    assert!(try_read_whole(&path).await.is_err());
}

fn one_tile_codestream(side: u32, block_size_exponent: u8, precincts: &[u8]) -> Vec<u8> {
    let signed_16_bits = 0x8f;
    let mut bytes = vec![0xff, 0x4f, 0xff, 0x51, 0, 41, 0, 0];
    for field in [side, side, 0, 0, side, side, 0, 0] {
        bytes.extend(field.to_be_bytes());
    }
    bytes.extend([0, 1, signed_16_bits, 1, 1]);
    let has_precincts = u8::from(!precincts.is_empty());
    let coding_bytes = 12 + precincts.len() as u8;
    let block = block_size_exponent - 2;
    bytes.extend([0xff, 0x52, 0, coding_bytes, has_precincts, 0, 0, 1, 0]);
    bytes.extend([0, block, block, 0, 1]);
    bytes.extend(precincts);
    bytes.extend([0xff, 0x5c, 0, 4, 0x40, 0x80]);
    bytes.extend([0xff, 0x90, 0, 10, 0, 0, 0, 0, 0, 15, 0, 1]);
    bytes.extend([0xff, 0x93, 0, 0xff, 0xd9]);
    bytes
}

fn open_error(name: &str, bytes: &[u8]) -> String {
    let directory = tempfile::tempdir().unwrap();
    let path = copy_with_aux_xml(directory.path(), name, bytes);
    Jp2Dataset::read(&path).unwrap_err().to_string()
}

#[tokio::test]
async fn a_few_bytes_declaring_vast_decode_tables_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let small = one_tile_codestream(400, 6, &[]);
    let path = copy_with_aux_xml(directory.path(), "elevation.j2k", &small);
    assert!(try_read_whole(&path).await.is_ok());
    let one_sample_precincts = one_tile_codestream(40_000, 6, &[0]);
    let four_pixel_blocks = one_tile_codestream(40_000, 2, &[]);
    for bytes in [one_sample_precincts, four_pixel_blocks] {
        let error = open_error("elevation.j2k", &bytes);
        assert!(error.contains("precincts and code-blocks"), "{error}");
    }
}

#[test]
fn a_file_of_a_million_empty_tile_parts_is_refused() {
    let codestream = one_tile_codestream(400, 6, &[]);
    let first_tile_part = codestream.windows(4).position(|w| w == [0xff, 0x90, 0, 10]);
    let mut bytes = codestream[..first_tile_part.unwrap()].to_vec();
    let empty_tile_part = [0xff, 0x90, 0, 10, 0, 0, 0, 0, 0, 14, 0, 0, 0xff, 0x93];
    bytes.extend(empty_tile_part.repeat(1_000_000));
    let error = open_error("elevation.j2k", &bytes);
    assert!(error.contains("1000000 tile-parts"), "{error}");
}

#[tokio::test(flavor = "multi_thread")]
async fn many_reads_at_once_and_from_rayon_threads_finish_with_every_cell() {
    let source = Jp2Src::open(&fixture("elevation.jp2"), ValueKind::Continuous).unwrap();
    let (expected, _) = geotiff("elevation.tif");
    let reads = (0..64).map(|_| read_whole(&source, 30.0));
    for chunk in futures::future::join_all(reads).await {
        assert_same_cells(&chunk, &expected);
    }
    let chunks: Vec<RasterChunk> = tokio::task::spawn_blocking(move || {
        rayon::broadcast(|_| futures::executor::block_on(read_whole(&source, 30.0)))
    })
    .await
    .unwrap();
    for chunk in &chunks {
        assert_same_cells(chunk, &expected);
    }
}
