use std::path::{Path, PathBuf};

use geoplumb::element::Source;
use geoplumb::elements::{MbtilesImages, TileServiceSrc, mbtiles_format};
use geoplumb::tile::XyzTile;
use geoplumb::{RasterChunk, WindowReq};
use rusqlite::Connection;
use rusqlite::types::Value;

fn png(side: u32, colour: png::ColorType, pixel: &[u8]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, side, side);
    encoder.set_color(colour);
    encoder.set_depth(png::BitDepth::Eight);
    let mut writer = encoder.write_header().unwrap();
    writer
        .write_image_data(&pixel.repeat((side * side) as usize))
        .unwrap();
    writer.finish().unwrap();
    bytes
}

struct StoredTile {
    zoom: i64,
    column: i64,
    row_from_south: i64,
    data: Value,
}

fn tile(zoom: i64, column: i64, row_from_south: i64, data: Vec<u8>) -> StoredTile {
    StoredTile {
        zoom,
        column,
        row_from_south,
        data: Value::Blob(data),
    }
}

fn write_mbtiles(directory: &Path, metadata: &[(&str, &str)], tiles: Vec<StoredTile>) -> PathBuf {
    let path = directory.join("tiles.mbtiles");
    let connection = Connection::open(&path).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE metadata (name text, value text);
             CREATE TABLE tiles (zoom_level integer, tile_column integer, tile_row integer, tile_data blob);",
        )
        .unwrap();
    for (name, value) in metadata {
        connection
            .execute("INSERT INTO metadata VALUES (?1, ?2)", [name, value])
            .unwrap();
    }
    for tile in tiles {
        let row = (tile.zoom, tile.column, tile.row_from_south, tile.data);
        connection
            .execute("INSERT INTO tiles VALUES (?1, ?2, ?3, ?4)", row)
            .unwrap();
    }
    path
}

async fn read(source: &TileServiceSrc, tile: XyzTile) -> geoplumb::Result<RasterChunk> {
    let request = WindowReq {
        bbox: tile.bbox(),
        resolution: tile.resolution(),
        time: None,
    };
    source.read(&request).await?.into_raster()
}

fn first_pixel(chunk: &RasterChunk) -> Vec<f64> {
    (0..chunk.bands.band_count())
        .map(|band| {
            let band = chunk.bands.band(band).unwrap().to_raster().unwrap();
            let first = band.data()[0];
            assert!(band.data().iter().all(|&value| value == first));
            first
        })
        .collect()
}

#[tokio::test]
async fn tiles_are_placed_from_the_south_and_missing_ones_are_transparent() {
    let directory = tempfile::tempdir().unwrap();
    let path = write_mbtiles(
        directory.path(),
        &[("format", "png"), ("bounds", "-180,-85,180,85")],
        vec![
            tile(0, 0, 0, png(256, png::ColorType::Rgb, &[1, 2, 3])),
            tile(1, 0, 0, png(256, png::ColorType::Rgba, &[10, 20, 30, 40])),
            tile(1, 1, 1, png(256, png::ColorType::Grayscale, &[90])),
        ],
    );
    let source = TileServiceSrc::mbtiles(&path, 4).unwrap();
    let at = |z, x, y| read(&source, XyzTile { z, x, y });
    // xyz rows count from the north, so the stored row 0 of zoom 1 is y 1
    let south_west = at(1, 0, 1).await.unwrap();
    let inside = south_west.bands.band(0).unwrap().to_raster().unwrap();
    assert_eq!(inside.data()[0], 10.0);
    assert_eq!(first_pixel(&at(1, 0, 0).await.unwrap()), [0.0; 4]);
    let north_east = at(1, 1, 0).await.unwrap();
    let last_row_first_cell = 255 * 256;
    let values: Vec<f64> = (0..4)
        .map(|band| {
            let band = north_east.bands.band(band).unwrap().to_raster().unwrap();
            band.data()[last_row_first_cell]
        })
        .collect();
    assert_eq!(values, [90.0, 90.0, 90.0, 255.0]);
}

#[tokio::test]
async fn a_coarser_pull_reads_the_coarser_zoom() {
    let directory = tempfile::tempdir().unwrap();
    let mut tiles = vec![tile(0, 0, 0, png(256, png::ColorType::Rgb, &[1, 2, 3]))];
    for column in 0..2 {
        for row in 0..2 {
            tiles.push(tile(
                1,
                column,
                row,
                png(256, png::ColorType::Rgb, &[7, 8, 9]),
            ));
        }
    }
    let path = write_mbtiles(directory.path(), &[("format", "png")], tiles);
    let source = TileServiceSrc::mbtiles(&path, 3).unwrap();
    let whole_world = read(&source, XyzTile { z: 0, x: 0, y: 0 }).await.unwrap();
    assert_eq!(first_pixel(&whole_world), [1.0, 2.0, 3.0]);
    let quarter = read(&source, XyzTile { z: 1, x: 0, y: 0 }).await.unwrap();
    assert_eq!(first_pixel(&quarter), [7.0, 8.0, 9.0]);
    assert_eq!(
        MbtilesImages::open(&path).unwrap().finest_first_sizes(),
        [(512.0, 512.0), (256.0, 256.0)]
    );
}

#[test]
fn a_rewritten_file_has_another_identity() {
    let directory = tempfile::tempdir().unwrap();
    let image = png(256, png::ColorType::Rgb, &[1, 2, 3]);
    let path = write_mbtiles(directory.path(), &[], vec![tile(0, 0, 0, image)]);
    let identity = || TileServiceSrc::mbtiles(&path, 4).unwrap().identity();
    let first = identity();
    assert_eq!(identity(), first);
    let file = std::fs::File::options().write(true).open(&path).unwrap();
    file.set_modified(std::time::SystemTime::now() - std::time::Duration::from_secs(3600))
        .unwrap();
    assert_ne!(identity(), first);
}

fn png_declaring(width: u32, height: u32) -> Vec<u8> {
    let mut bytes = png(256, png::ColorType::Rgba, &[1, 2, 3, 4]);
    // a png's IHDR chunk type is at byte 12, its size after it and their checksum at byte 29
    bytes[16..20].copy_from_slice(&width.to_be_bytes());
    bytes[20..24].copy_from_slice(&height.to_be_bytes());
    let mut checksum = flate2::Crc::new();
    checksum.update(&bytes[12..29]);
    bytes[29..33].copy_from_slice(&checksum.sum().to_be_bytes());
    bytes
}

#[tokio::test]
async fn corrupt_and_oversized_files_are_errors() {
    let image = || png(256, png::ColorType::Rgb, &[1, 2, 3]);
    let refused = |metadata: &[(&str, &str)], tiles: Vec<StoredTile>, expected: &str| {
        let directory = tempfile::tempdir().unwrap();
        let path = write_mbtiles(directory.path(), metadata, tiles);
        let error = TileServiceSrc::mbtiles(&path, 4).err().unwrap().to_string();
        assert!(error.contains(expected), "{expected:?} is not in {error}");
    };
    refused(&[], vec![], "holds no tiles");
    refused(&[("format", "pbf")], vec![tile(0, 0, 0, image())], "vector");
    refused(&[], vec![tile(23, 0, 0, image())], "zoom level 23");
    refused(&[], vec![tile(-1, 0, 0, image())], "zoom level -1");
    refused(
        &[("minzoom", "5"), ("maxzoom", "3")],
        vec![tile(3, 0, 0, image())],
        "first zoom level is 5",
    );
    refused(
        &[("minzoom", "0"), ("maxzoom", "4")],
        vec![tile(3, 0, 0, image())],
        "no tile at zoom 4",
    );
    refused(
        &[],
        vec![tile(0, i64::MIN, 0, image()), tile(0, i64::MAX, 0, image())],
        "the bounds are",
    );
    refused(
        &[],
        vec![tile(0, 0, 0, png_declaring(100_000, 100_000))],
        "square ones",
    );
    refused(&[], vec![tile(0, 0, 0, b"\x89PNG\r\n".to_vec())], "png");
    refused(
        &[],
        vec![tile(0, 0, 0, vec![0xFF, 0xD8, 0xFF, 0xE0])],
        "jpeg",
    );
    refused(&[], vec![tile(0, 0, 0, b"nothing".to_vec())], "starts");
    let text = StoredTile {
        data: Value::Text("text".into()),
        ..tile(0, 0, 0, Vec::new())
    };
    refused(&[], vec![text], "not a blob");
    let oversized = tile(0, 0, 0, vec![0; (64 << 20) + 1]);
    refused(&[], vec![oversized], "67108864 is the most read");

    let directory = tempfile::tempdir().unwrap();
    let mut truncated = image();
    truncated.truncate(truncated.len() / 2);
    let path = write_mbtiles(
        directory.path(),
        &[],
        vec![
            tile(1, 0, 0, image()),
            tile(1, 0, 1, truncated),
            tile(1, 1, 0, png_declaring(100_000, 100_000)),
            tile(1, 1, 1, png(512, png::ColorType::Rgb, &[1, 2, 3])),
        ],
    );
    let source = TileServiceSrc::mbtiles(&path, 4).unwrap();
    let north_west = read(&source, XyzTile { z: 1, x: 0, y: 0 }).await;
    let error = north_west.unwrap_err().to_string();
    assert!(error.contains("tile 1/0/0"), "{error}");
    for (x, y) in [(1, 1), (1, 0)] {
        let error = read(&source, XyzTile { z: 1, x, y }).await.unwrap_err();
        assert!(error.to_string().contains("not 256 x 256"), "{error}");
    }

    let garbage = directory.path().join("garbage.mbtiles");
    std::fs::write(&garbage, vec![7; 5000]).unwrap();
    assert!(TileServiceSrc::mbtiles(&garbage, 4).is_err());
    assert!(mbtiles_format(&garbage).is_err());
    let whole = std::fs::read(&path).unwrap();
    std::fs::write(&garbage, &whole[..whole.len() / 2]).unwrap();
    assert!(TileServiceSrc::mbtiles(&garbage, 4).is_err());
}
