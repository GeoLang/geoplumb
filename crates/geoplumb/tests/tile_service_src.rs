use std::collections::HashMap;
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::get;
use geoplumb::element::Source;
use geoplumb::elements::{TileServiceSrc, WmsSrc};
use geoplumb::tile::XyzTile;
use geoplumb::{Bbox, RasterChunk, WindowReq};

fn png(width: u32, height: u32, rgb: [u8; 3]) -> Vec<u8> {
    let mut bytes = Vec::new();
    let mut encoder = png::Encoder::new(&mut bytes, width, height);
    encoder.set_color(png::ColorType::Rgb);
    encoder.set_depth(png::BitDepth::Eight);
    let pixels: Vec<u8> = (0..width * height).flat_map(|_| rgb).collect();
    encoder
        .write_header()
        .unwrap()
        .write_image_data(&pixels)
        .unwrap();
    bytes
}

async fn serve(app: axum::Router) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    format!("http://{address}")
}

fn band_values(chunk: &RasterChunk, band: usize) -> Vec<f64> {
    chunk
        .bands
        .band(band)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec()
}

async fn xyz_tile(Path((z, x, file)): Path<(u8, u8, String)>) -> (StatusCode, Vec<u8>) {
    let y: u8 = file.trim_end_matches(".png").parse().unwrap();
    if (z, x, y) == (1, 0, 0) {
        return (StatusCode::NOT_FOUND, Vec::new());
    }
    (StatusCode::OK, png(256, 256, [z * 10, x, y]))
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn xyz_reads_the_zoom_of_the_pull_and_a_missing_tile_as_zeros() {
    let host = serve(axum::Router::new().route("/{z}/{x}/{file}", get(xyz_tile))).await;
    let source = TileServiceSrc::xyz(&format!("{host}/{{z}}/{{x}}/{{y}}.png"), 2, 4).unwrap();
    let read = |tile: XyzTile| {
        let source = &source;
        async move {
            let req = WindowReq {
                bbox: tile.bbox(),
                resolution: tile.resolution(),
                time: None,
            };
            source.read(&req).await.unwrap().into_raster().unwrap()
        }
    };

    let east = read(XyzTile { z: 1, x: 1, y: 0 }).await;
    let expected = [10.0, 1.0, 0.0, 255.0];
    for (band, value) in expected.into_iter().enumerate() {
        assert!(
            band_values(&east, band).iter().all(|&cell| cell == value),
            "band {band} of tile 1/1/0 is not {value}"
        );
    }
    let missing = read(XyzTile { z: 1, x: 0, y: 0 }).await;
    for band in 0..4 {
        assert!(band_values(&missing, band).iter().all(|&cell| cell == 0.0));
    }
}

type Requests = Arc<Mutex<Vec<HashMap<String, String>>>>;

async fn get_map(
    State(requests): State<Requests>,
    Query(query): Query<HashMap<String, String>>,
) -> Vec<u8> {
    let (width, height) = (
        query["width"].parse().unwrap(),
        query["height"].parse().unwrap(),
    );
    requests.lock().unwrap().push(query);
    png(width, height, [50, 60, 70])
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn wms_130_orders_a_latitude_first_bbox_and_clamps_at_the_image_edge() {
    let requests = Requests::default();
    let app = axum::Router::new()
        .route("/wms", get(get_map))
        .with_state(requests.clone());
    let host = serve(app).await;
    let url =
        format!("{host}/wms?VERSION=1.3.0&LAYERS=a&CRS=EPSG:4326&BBOX=40,0,50,20&FORMAT=image/png");
    let source = tokio::task::spawn_blocking(move || WmsSrc::open(&url))
        .await
        .unwrap()
        .unwrap();
    assert_eq!(source.extent(), Some(Bbox::new(0.0, 40.0, 20.0, 50.0)));
    // the longer side, 20 degrees, is 2^30 pixels, so a 1024 pixel chunk of level 20 is 20 degrees wide
    let resolution = 20.0 / 1024.0;
    let req = WindowReq {
        bbox: Bbox::new(0.0, 30.0, 20.0, 50.0),
        resolution,
        time: None,
    };
    let chunk = source.read(&req).await.unwrap().into_raster().unwrap();

    let sent = requests.lock().unwrap()[0].clone();
    assert_eq!(
        sent["bbox"],
        "40.00000000,0.00000000,50.00000000,20.00000000"
    );
    assert_eq!(
        (sent["width"].as_str(), sent["height"].as_str()),
        ("1024", "512")
    );
    assert_eq!(
        (sent["crs"].as_str(), sent["transparent"].as_str()),
        ("EPSG:4326", "FALSE")
    );
    let red = band_values(&chunk, 0);
    let (inside, outside) = red.split_at(1024 * 512);
    assert!(inside.iter().all(|&cell| cell == 50.0));
    assert!(outside.iter().all(|&cell| cell == 0.0));
}
