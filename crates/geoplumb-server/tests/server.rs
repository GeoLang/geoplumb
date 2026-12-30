//! config parsing, the `t` parameter, and the routes over a cog layer
//! built from a synthetic geotiff written at test time, so nothing here
//! touches the network

#[path = "../../geoplumb/tests/gpkg_fixture/mod.rs"]
mod gpkg_fixture;
#[path = "../../geoplumb/tests/hosted_file/mod.rs"]
mod hosted_file;

#[path = "../../geoplumb/tests/hosted_directory/mod.rs"]
mod hosted_directory;

use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::Path;
use std::process::Command;

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode};
use geoplumb::caps::ValueKind;
use geoplumb_server::config::{
    BinaryOpConfig, BurnConfig, ColorSelectionConfig, Config, DespeckleConfig, FaninConfig,
    FocalOpConfig, GridConfig, LayerConfig, OpConfig, SourceConfig, UnaryOpConfig, ValueKindConfig,
};
use geoplumb_server::{Layer, parse_time, router};
use jung_mvt::{AttributeValue, TileGeometry, VectorLayer, decode_tile};
use nubis_core::{Point3, PointCloud, write_las, write_laz};
use rusqlite::types::Value;
use shapefile::PolygonRing;
use shapefile::dbase::{FieldValue, Record, TableWriterBuilder};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, GeoTiffMetadata, Raster,
    write_cog, write_cog_bands,
};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Polygon};
use tower::ServiceExt;

const W: usize = 600;
const H: usize = 400;
const CELL: f64 = 0.001;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

/// an alpine-ish dem, a smooth 300 to 700 surface
fn dem_values() -> Vec<f64> {
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            let lon = ORIGIN_X + (col as f64 + 0.5) * CELL;
            let lat = ORIGIN_Y - (row as f64 + 0.5) * CELL;
            data.push(500.0 + 200.0 * (lon * 8.0).sin() * (lat * 8.0).cos());
        }
    }
    data
}

fn cog_params() -> CogParams {
    CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 2,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_width: CELL,
        pixel_height: CELL,
        compression: Compression::Deflate,
        ..CogParams::default()
    }
}

/// the dem as a deflate cog, the fixture a `cog` layer serves
fn dem_cog() -> Vec<u8> {
    let raster = Raster::from_vec(W, H, dem_values(), CELL, f64::NAN).unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &cog_params(), &mut buf).unwrap();
    buf.into_inner()
}

/// how far the second band of the two-band fixture sits above the first,
/// a gap the resampling leaves alone because both bands warp together
const BAND_LIFT: f64 = 1000.0;

/// the dem beside a copy of it lifted, so a reader of a served tile can
/// tell the two bands apart and check both survived
fn banded_dem_cog() -> Vec<u8> {
    let base = dem_values();
    let lifted = base.iter().map(|v| v + BAND_LIFT).collect();
    let bands = BandedRaster::new(vec![
        Raster::from_vec(W, H, base, CELL, f64::NAN).unwrap(),
        Raster::from_vec(W, H, lifted, CELL, f64::NAN).unwrap(),
    ])
    .unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog_bands(&bands, &cog_params(), &mut buf).unwrap();
    buf.into_inner()
}

/// vertex spacing of the geojson fixture, close enough to a z12 tile's
/// ground resolution that the source's ladder starts there
const PARCEL_STEP: f64 = 0.0005;
const PARCEL_MIN_LAT: f64 = 46.70;
const PARCEL_MAX_LAT: f64 = 46.85;

fn box_ring(min_lon: f64, min_lat: f64, max_lon: f64, max_lat: f64) -> Vec<[f64; 2]> {
    let corners = [
        (min_lon, min_lat),
        (max_lon, min_lat),
        (max_lon, max_lat),
        (min_lon, max_lat),
        (min_lon, min_lat),
    ];
    let mut ring = Vec::new();
    for edge in corners.windows(2) {
        let (a, b) = (edge[0], edge[1]);
        let steps = ((b.0 - a.0).hypot(b.1 - a.1) / PARCEL_STEP).ceil() as usize;
        for step in 0..steps {
            let t = step as f64 / steps as f64;
            ring.push([a.0 + t * (b.0 - a.0), a.1 + t * (b.1 - a.1)]);
        }
    }
    ring.push([min_lon, min_lat]);
    ring
}

/// two squares meeting at 7.35, each with its own depth and zone name,
/// together covering the tile the render test asks for
fn parcels_geojson() -> String {
    let parcel = |min_lon: f64, max_lon: f64, depth: f64, zone: &str| {
        serde_json::json!({
            "type": "Feature",
            "properties": { "depth": depth, "zone": zone },
            "geometry": {
                "type": "Polygon",
                "coordinates": [box_ring(min_lon, PARCEL_MIN_LAT, max_lon, PARCEL_MAX_LAT)],
            },
        })
    };
    serde_json::json!({
        "type": "FeatureCollection",
        "features": [
            parcel(7.25, 7.35, 1.0, "shallow"),
            parcel(7.35, 7.45, 3.0, "deep"),
        ],
    })
    .to_string()
}

/// the eastern edge of the clip boundary, inside the rendered tile so the
/// cut takes a visible bite out of it
const BOUNDARY_MAX_LON: f64 = 7.32;

/// one polygon over the western part of the tile, the fixture a `vec_clip`
/// cuts against
fn boundary_geojson() -> String {
    serde_json::json!({
        "type": "Polygon",
        "coordinates": [box_ring(7.20, PARCEL_MIN_LAT, BOUNDARY_MAX_LON, PARCEL_MAX_LAT)],
    })
    .to_string()
}

fn source_of(layer: &LayerConfig) -> &SourceConfig {
    layer.source.as_ref().expect("a layer with one source")
}

/// the xyz tile holding a lon/lat, the slippy-map formula
fn tile_of(z: u8, lon: f64, lat: f64) -> (u32, u32) {
    let n = f64::from(1u32 << z);
    let x = ((lon + 180.0) / 360.0 * n).floor() as u32;
    let r = lat.to_radians();
    let y =
        ((1.0 - (r.tan() + 1.0 / r.cos()).ln() / std::f64::consts::PI) / 2.0 * n).floor() as u32;
    (x, y)
}

/// half the side of the web mercator square, the extent an xyz grid covers
const HALF_WORLD: f64 = 20_037_508.342_789_244;

/// the web mercator bounds of an xyz tile, min x, min y, max x, max y
fn tile_bounds(z: u8, x: u32, y: u32) -> (f64, f64, f64, f64) {
    let side = 2.0 * HALF_WORLD / f64::from(1u32 << z);
    let min_x = -HALF_WORLD + f64::from(x) * side;
    let max_y = HALF_WORLD - f64::from(y) * side;
    (min_x, max_y - side, min_x + side, max_y)
}

/// how far past the rendered tile the point cloud reaches, room for the
/// idw search radius at the tile's own edge
const LAS_MARGIN: f64 = 400.0;
/// point spacing in metres, under the 38 m a z12 tile's pixel covers, so
/// the source's ladder starts at the tile rather than above it
const LAS_STEP: f64 = 30.0;
/// the one height every point carries, so the idw grid over them has a
/// value the test can name
const LAS_HEIGHT: f64 = 120.0;
/// shifts the cloud off the tile's own cell grid, so the points do not
/// line up with the cell nodes the idw interpolates at
const LAS_OFFSET: f64 = 7.0;

/// a flat cloud over the rendered tile. its coordinates are web mercator
/// metres, where the 1 mm las quantisation is far under the spacing, which
/// lon/lat degrees would not be
fn heights_cloud() -> PointCloud {
    let (tile_x, tile_y) = tile_of(12, 7.3, 46.8);
    let (min_x, min_y, max_x, max_y) = tile_bounds(12, tile_x, tile_y);
    let mut points = Vec::new();
    let mut y = min_y - LAS_MARGIN + LAS_OFFSET;
    while y <= max_y + LAS_MARGIN {
        let mut x = min_x - LAS_MARGIN + LAS_OFFSET;
        while x <= max_x + LAS_MARGIN {
            points.push(Point3::new(x, y, LAS_HEIGHT));
            x += LAS_STEP;
        }
        y += LAS_STEP;
    }
    PointCloud::from_points(points)
}

fn heights_las() -> Vec<u8> {
    let mut out = Vec::new();
    write_las(&heights_cloud(), &mut out).unwrap();
    out
}

/// writes the fixture into `dir` and gives back the path a layer file
/// names it by
fn write_dem(dir: &Path) -> String {
    let path = dir.join("dem.tif");
    std::fs::write(&path, dem_cog()).unwrap();
    // windows temp paths hold `\U`, a unicode escape in a basic toml string
    path.display().to_string().replace('\\', "/")
}

/// writes the geojson fixture into `dir` and gives back the path a layer
/// file names it by
fn write_parcels(dir: &Path) -> String {
    let path = dir.join("parcels.geojson");
    std::fs::write(&path, parcels_geojson()).unwrap();
    path.display().to_string().replace('\\', "/")
}

// the geojson parcels as a geopackage feature table
fn write_parcels_gpkg(dir: &Path) -> String {
    let parcel = |id: i64, min_lon: f64, max_lon: f64, depth: f64, zone: &str| {
        let ring: Vec<Coord> = box_ring(min_lon, PARCEL_MIN_LAT, max_lon, PARCEL_MAX_LAT)
            .into_iter()
            .map(|[x, y]| Coord::new(x, y))
            .collect();
        gpkg_fixture::FixtureFeature {
            id,
            geometry: FeatureGeometry::Polygon(Polygon::from_coords(&ring)),
            properties: vec![Value::Real(depth), Value::Text(zone.to_string())],
        }
    };
    let path = dir.join("parcels.gpkg");
    gpkg_fixture::write_geopackage(
        &path,
        &gpkg_fixture::Layer {
            srs: gpkg_fixture::WGS84,
            columns: &[("depth", "REAL"), ("zone", "TEXT")],
            features: &[
                parcel(1, 7.25, 7.35, 1.0, "shallow"),
                parcel(2, 7.35, 7.45, 3.0, "deep"),
            ],
            rtree: true,
        },
    );
    path.display().to_string().replace('\\', "/")
}

/// writes a geojson file into `dir` and gives back the path a layer file
/// names it by
fn write_geojson(dir: &Path, name: &str, text: String) -> String {
    let path = dir.join(name);
    std::fs::write(&path, text).unwrap();
    path.display().to_string().replace('\\', "/")
}

/// a one-layer file over a cog written into `dir`
fn cog_layer_file(dir: &Path) -> String {
    format!(
        r#"
[[layer]]
name = "dem"
source = {{ kind = "cog", path = "{}" }}

[[layer.op]]
kind = "hillshade"
azimuth = 315.0
altitude = 45.0
"#,
        write_dem(dir)
    )
}

fn app(text: &str) -> Router {
    let config = Config::parse(text).expect("the layer file must parse");
    let layers = Layer::build_all(config, 64 << 20, None, None).expect("the layers must build");
    router(layers, None)
}

/// the response's content type beside its body, which only the encoding
/// test looks at
async fn get_typed(app: &Router, uri: &str) -> (StatusCode, String, Vec<u8>) {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let status = response.status();
    let content_type = response
        .headers()
        .get(axum::http::header::CONTENT_TYPE)
        .map(|v| v.to_str().unwrap().to_string())
        .unwrap_or_default();
    let body = axum::body::to_bytes(response.into_body(), 8 << 20)
        .await
        .unwrap();
    (status, content_type, body.to_vec())
}

async fn get(app: &Router, uri: &str) -> (StatusCode, Vec<u8>) {
    let (status, _, body) = get_typed(app, uri).await;
    (status, body)
}

/// every pixel of a grayscale-alpha png as gray beside alpha
fn png_pixels(bytes: &[u8]) -> Vec<(u8, u8)> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .expect("a png");
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!(info.color_type, png::ColorType::GrayscaleAlpha);
    buf[..info.buffer_size()]
        .as_chunks::<2>()
        .0
        .iter()
        .map(|px| (px[0], px[1]))
        .collect()
}

/// the gray value of every pixel the png marks opaque, so an empty tile
/// is distinguishable from one that actually rendered data and two tiles
/// are comparable pixel by pixel
fn opaque_grays(bytes: &[u8]) -> Vec<u8> {
    png_pixels(bytes)
        .into_iter()
        .filter(|(_, alpha)| *alpha == 255)
        .map(|(gray, _)| gray)
        .collect()
}

fn opaque_pixels(bytes: &[u8]) -> usize {
    opaque_grays(bytes).len()
}

const FULL: &str = r#"
[[layer]]
name = "ndvi"
source = { kind = "stac", api = "https://example.test/v1", collection = "sentinel-2-l2a", assets = ["red", "nir"], bbox = [7.0, 46.3, 8.0, 46.9], datetime = "2025-06-01T00:00:00Z/2025-09-01T00:00:00Z", composite = "median" }

[[layer.op]]
kind = "bandmath"
expr = "(b1 - b0) / (b1 + b0)"
min = -1.0
max = 1.0

[[layer]]
name = "dem"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.op]]
kind = "hillshade"
azimuth = 315.0
altitude = 45.0

[[layer]]
name = "slope"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.op]]
kind = "slope"

[[layer]]
name = "aspect"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.op]]
kind = "aspect"
"#;

/// one layer per single-input raster op, each over the same cog, with the
/// path filled in at test time. the dem is a smooth 300 to 700 surface and
/// the tile the render test asks for holds roughly 310 to 393 of it, which
/// is what the class break and every gray range here are picked against
const EVERY_OP: &str = r#"
[[layer]]
name = "plain"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 300.0, max = 400.0 }

[[layer]]
name = "focal"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 300.0, max = 400.0 }

[[layer.op]]
kind = "focal"
op = "mean"
radius = 2

[[layer]]
name = "despeckled"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 300.0, max = 400.0 }

[[layer.op]]
kind = "despeckle"
filter = "gammamap"
radius = 2
looks = 4.4

[[layer]]
name = "reclassified"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 3.0 }

[[layer.op]]
kind = "reclassify"
classes = [
    { min = 0.0, max = 350.0, value = 1.0 },
    { min = 350.0, max = 1000.0, value = 2.0 },
]

[[layer]]
name = "masked"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 3.0 }

[[layer.op]]
kind = "reclassify"
classes = [
    { min = 0.0, max = 350.0, value = 1.0 },
    { min = 350.0, max = 1000.0, value = 2.0 },
]

[[layer.op]]
kind = "mask"
band = 0
valid_values = [1.0]

[[layer]]
name = "rooted"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 17.0, max = 20.0 }

[[layer.op]]
kind = "unary"
op = "sqrt"

[[layer]]
name = "convolved"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 300.0, max = 400.0 }

[[layer.op]]
kind = "convolve"
kernel = [
    [0.0625, 0.125, 0.0625],
    [0.125, 0.25, 0.125],
    [0.0625, 0.125, 0.0625],
]
"#;

const EVERY_OP_LAYER: [&str; 7] = [
    "plain",
    "focal",
    "despeckled",
    "reclassified",
    "masked",
    "rooted",
    "convolved",
];

/// class 1 and class 2 stretched over the `gray = { min = 0.0, max = 3.0 }`
/// the reclassified layers name
const CLASS_ONE_GRAY: u8 = 85;
const CLASS_TWO_GRAY: u8 = 170;

fn every_op_layer_file(dir: &Path) -> String {
    EVERY_OP.replace("COG_PATH", &write_dem(dir))
}

/// the dem plain, mosaicked against itself, and subtracted from itself
/// lifted 50 m, so both fan-in elements have a reference to be checked
/// against
const FAN_IN: &str = r#"
[[layer]]
name = "plain"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 300.0, max = 400.0 }

[[layer]]
name = "mosaicked"
fanin = { kind = "mosaic" }
gray = { min = 300.0, max = 400.0 }

[[layer.input]]
source = { kind = "cog", path = "COG_PATH" }

[[layer.input]]
source = { kind = "cog", path = "COG_PATH" }

[[layer]]
name = "dropped"
fanin = { kind = "combine", op = "subtract" }
gray = { min = -200.0, max = 0.0 }

[[layer.input]]
source = { kind = "cog", path = "COG_PATH" }

[[layer.input]]
source = { kind = "cog", path = "COG_PATH" }

[[layer.input.op]]
kind = "unary"
op = { add = 50.0 }
"#;

/// -50 m stretched over the -200 to 0 range the `dropped` layer names
const DROPPED_GRAY: u8 = 191;

const GEOJSON: &str = r#"
[[layer]]
name = "parcels"
source = { kind = "geojson", path = "GEOJSON_PATH" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "rasterize"
burn = { property = "depth" }
"#;

const GPKG: &str = r#"
[[layer]]
name = "parcels"
source = { kind = "gpkg", path = "GPKG_PATH", table = "TABLE_NAME", crs = 4326 }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "rasterize"
burn = { property = "depth" }
"#;

fn gpkg_layer_file(path: &str) -> String {
    GPKG.replace("GPKG_PATH", path)
        .replace("TABLE_NAME", gpkg_fixture::TABLE)
}

/// the two parcel depths, 1.0 and 3.0, over the 0 to 4 range the layer names
const SHALLOW_GRAY: u8 = 64;
const DEEP_GRAY: u8 = 191;

/// one layer per vector op, each over the same parcels and each ending in
/// the rasterize that turns what the op left into pixels. every layer
/// stretches over the same 0 to 4 range the plain `parcels` layer does
const VEC_OPS: &str = r#"
[[layer]]
name = "filtered"
source = { kind = "geojson", path = "GEOJSON_PATH" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "vec_filter"
where = "zone = 'shallow'"

[[layer.op]]
kind = "rasterize"
burn = { property = "depth" }

[[layer]]
name = "renamed"
source = { kind = "geojson", path = "GEOJSON_PATH" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "vec_schema"
rename = { depth = "elevation" }

[[layer.op]]
kind = "rasterize"
burn = { property = "elevation" }

[[layer]]
name = "dropped"
source = { kind = "geojson", path = "GEOJSON_PATH" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "vec_schema"
drop = ["depth"]

[[layer.op]]
kind = "rasterize"
burn = { property = "depth" }

[[layer]]
name = "filled"
source = { kind = "geojson", path = "GEOJSON_PATH" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "vec_schema"
add = { fill = 2.5 }

[[layer.op]]
kind = "rasterize"
burn = { property = "fill" }

[[layer]]
name = "computed"
source = { kind = "geojson", path = "GEOJSON_PATH" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "vec_expression"
expressions = { level = "$prop.depth" }

[[layer.op]]
kind = "rasterize"
burn = { property = "level" }

[[layer]]
name = "clipped"
source = { kind = "geojson", path = "GEOJSON_PATH" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "vec_clip"
boundary = "BOUNDARY_PATH"

[[layer.op]]
kind = "rasterize"
burn = { property = "depth" }
"#;

/// the 2.5 the `filled` layer adds to every feature, over the same 0 to 4.
/// a value the gray scaling does not land halfway between two bytes, so
/// the reprojection's last bit cannot tip it either way
const FILL_GRAY: u8 = 159;

/// the same flat cloud gridded three ways: the idw defaults, a min_points
/// no cell of this cloud reaches, and a search radius under the spacing
const LAS: &str = r#"
[[layer]]
name = "heights"
source = { kind = "las", path = "LAS_PATH", crs = 3857 }
gray = { min = 0.0, max = 300.0 }

[[layer.op]]
kind = "idw"

[[layer]]
name = "sparse"
source = { kind = "las", path = "LAS_PATH", crs = 3857 }
gray = { min = 0.0, max = 300.0 }

[[layer.op]]
kind = "idw"
min_points = 1000

[[layer]]
name = "pinpoint"
source = { kind = "las", path = "LAS_PATH", crs = 3857 }
gray = { min = 0.0, max = 300.0 }

[[layer.op]]
kind = "idw"
power = 3.0
radius_px = 0.25
"#;

/// the cloud's one height over the 0 to 300 range the las layers name
const HEIGHT_GRAY: u8 = 102;

fn las_layer_file(dir: &Path) -> String {
    let path = dir.join("heights.las");
    std::fs::write(&path, heights_las()).unwrap();
    LAS.replace("LAS_PATH", &path.display().to_string().replace('\\', "/"))
}

const COPC: &str = r#"
[[layer]]
name = "copc-heights"
source = { kind = "copc", path = "COPC_PATH", crs = 3857 }
gray = { min = 0.0, max = 300.0 }

[[layer.op]]
kind = "idw"
"#;

fn copc_layer_file(dir: &Path) -> String {
    let las_path = dir.join("heights.las");
    std::fs::write(&las_path, heights_las()).unwrap();
    let copc_path = dir.join("heights.copc.laz");
    copc_writer::convert_las_to_copc_streaming(
        &las_path,
        &copc_path,
        &copc_writer::CopcWriterParams::default(),
        dir,
        &copc_core::NeverCancel,
    )
    .unwrap();
    COPC.replace(
        "COPC_PATH",
        &copc_path.display().to_string().replace('\\', "/"),
    )
}

/// the plain parcels layer beside one layer per vector op, all over the
/// same fixtures written into `dir`
fn vec_ops_layer_file(dir: &Path) -> String {
    let parcels = write_parcels(dir);
    let boundary = write_geojson(dir, "boundary.geojson", boundary_geojson());
    format!("{GEOJSON}{VEC_OPS}")
        .replace("GEOJSON_PATH", &parcels)
        .replace("BOUNDARY_PATH", &boundary)
}

#[test]
fn config_parses_sources_ops_and_their_order() {
    let config = Config::parse(FULL).unwrap();
    assert_eq!(config.layers.len(), 4);

    let ndvi = &config.layers[0];
    assert_eq!(ndvi.name, "ndvi");
    let search = source_of(ndvi).stac_search().expect("a stac source");
    assert_eq!(search.collection, "sentinel-2-l2a");
    assert_eq!(search.assets, ["red", "nir"]);
    assert_eq!(
        search.datetime.as_deref(),
        Some("2025-06-01T00:00:00Z/2025-09-01T00:00:00Z")
    );
    assert_eq!(search.composite, geoplumb::elements::Composite::Median);
    assert_eq!(search.bbox, [7.0, 46.3, 8.0, 46.9]);
    match &ndvi.ops[..] {
        [OpConfig::Bandmath { expr, min, max }] => {
            assert_eq!(expr, "(b1 - b0) / (b1 + b0)");
            assert_eq!((*min, *max), (-1.0, 1.0));
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    let dem = &config.layers[1];
    assert!(source_of(dem).stac_search().is_none());
    match source_of(dem) {
        SourceConfig::Cog {
            path,
            url,
            value_kind,
            nodata,
            poll_seconds,
            rpc,
        } => {
            assert_eq!(path.as_deref(), Some(Path::new("/data/dem.tif")));
            assert_eq!(*poll_seconds, None);
            assert!(rpc.is_none());
            assert_eq!(*url, None);
            assert!(matches!(value_kind, ValueKindConfig::Continuous));
            assert_eq!(*nodata, None);
        }
        other => panic!("unexpected source: {other:?}"),
    }
    assert!(matches!(dem.ops[..], [OpConfig::Hillshade { .. }]));
    assert!(matches!(config.layers[2].ops[..], [OpConfig::Slope { .. }]));
    assert!(matches!(config.layers[3].ops[..], [OpConfig::Aspect]));
}

const CATEGORICAL: &str = r#"
[[layer]]
name = "landcover"
source = { kind = "cog", path = "/data/landcover.tif", value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }

[[layer]]
name = "scenes"
source = { kind = "stac", api = "https://example.test", collection = "landcover", assets = ["map"], bbox = [7.0, 46.3, 8.0, 46.9], value_kind = "categorical" }
gray = { min = 0.0, max = 100.0 }
"#;

#[test]
fn config_parses_a_categorical_value_kind() {
    let config = Config::parse(CATEGORICAL).unwrap();
    assert!(matches!(
        source_of(&config.layers[0]),
        SourceConfig::Cog {
            value_kind: ValueKindConfig::Categorical,
            ..
        }
    ));
    let search = source_of(&config.layers[1])
        .stac_search()
        .expect("a stac source");
    assert_eq!(
        search.value_kinds,
        BTreeMap::from([("map".to_string(), ValueKind::Categorical)])
    );

    let err = Config::parse(&CATEGORICAL.replacen("\"categorical\"", "\"ordinal\"", 1))
        .expect_err("an unknown value kind parsed");
    assert!(err.contains("ordinal"), "{err}");
}

#[test]
fn config_parses_a_peak_value_kind() {
    let config = Config::parse(&CATEGORICAL.replace("\"categorical\"", "\"peak\"")).unwrap();
    assert!(matches!(
        source_of(&config.layers[0]),
        SourceConfig::Cog {
            value_kind: ValueKindConfig::Peak,
            ..
        }
    ));
    let search = source_of(&config.layers[1])
        .stac_search()
        .expect("a stac source");
    assert_eq!(
        search.value_kinds,
        BTreeMap::from([("map".to_string(), ValueKind::Peak)])
    );

    let per_asset = PER_ASSET_KINDS.replace(
        "value_kind = { scl = \"categorical\" }",
        "composite = \"median\", value_kind = { red = \"peak\" }",
    );
    let config = Config::parse(&per_asset).unwrap_or_else(|e| panic!("{e}"));
    let search = source_of(&config.layers[0])
        .stac_search()
        .expect("a stac source");
    assert_eq!(
        search.asset_value_kinds().unwrap(),
        [ValueKind::Peak, ValueKind::Continuous]
    );
}

const PER_ASSET_KINDS: &str = r#"
[[layer]]
name = "clear"
source = { kind = "stac", api = "https://example.test", collection = "sentinel-2-l2a", assets = ["red", "scl"], bbox = [7.0, 46.3, 8.0, 46.9], value_kind = { scl = "categorical" } }
gray = { min = 0.0, max = 3000.0 }
"#;

#[test]
fn config_parses_a_value_kind_per_stac_asset() {
    let config = Config::parse(PER_ASSET_KINDS).unwrap();
    let search = source_of(&config.layers[0])
        .stac_search()
        .expect("a stac source");
    assert_eq!(
        search.asset_value_kinds().unwrap(),
        [ValueKind::Continuous, ValueKind::Categorical]
    );

    let err = Config::parse(&PER_ASSET_KINDS.replace("scl = ", "qa = "))
        .expect_err("a value kind for no asset parsed");
    assert!(err.contains("qa"), "{err}");

    let err = Config::parse(
        &PER_ASSET_KINDS.replace("value_kind = {", "composite = \"median\", value_kind = {"),
    )
    .expect_err("a median over a categorical asset parsed");
    assert!(err.contains("median") && err.contains("scl"), "{err}");
}

const CATEGORICAL_STAC: &str = r#"
[[layer]]
name = "scenes"
source = { kind = "stac", api = "https://example.test", collection = "landcover", assets = ["map"], bbox = [7.0, 46.3, 8.0, 46.9], value_kind = "categorical", composite = COMPOSITE }
gray = { min = 0.0, max = 100.0 }
"#;

#[test]
fn a_categorical_stac_layer_refuses_the_composites_that_blend_values() {
    for (composite, name) in [
        ("\"mean\"", "mean"),
        ("\"median\"", "median"),
        ("{ percentile = 90.0 }", "percentile"),
        ("\"stddev\"", "stddev"),
        ("{ gapfill = { longest_gap_days = 30 } }", "gapfill"),
    ] {
        let err = Config::parse(&CATEGORICAL_STAC.replace("COMPOSITE", composite))
            .expect_err("a blending composite parsed over categorical values");
        assert!(err.contains(name), "{err}");
        assert!(err.contains("layer scenes"), "{err}");
    }
    for composite in ["\"latest\"", "\"min\"", "\"max\"", "\"count\""] {
        Config::parse(&CATEGORICAL_STAC.replace("COMPOSITE", composite))
            .unwrap_or_else(|e| panic!("{composite}: {e}"));
    }
}

fn write_classes(dir: &Path) -> String {
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            data.push(1.0 + ((col / 7 + row / 5) % 2) as f64);
        }
    }
    let raster = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    let params = CogParams {
        // terrano averages the overviews it writes
        overview_levels: 0,
        ..cog_params()
    };
    let path = dir.join("classes.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog(&raster, &params, &mut file).unwrap();
    path.display().to_string().replace('\\', "/")
}

const CLASS_LAYERS: &str = r#"
[[layer]]
name = "classes"
source = { kind = "cog", path = "CLASS_PATH", value_kind = "categorical" }
gray = { min = 0.0, max = 3.0 }

[[layer]]
name = "blended"
source = { kind = "cog", path = "CLASS_PATH" }
gray = { min = 0.0, max = 3.0 }
"#;

#[tokio::test]
async fn a_categorical_cog_layer_serves_only_its_codes() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&CLASS_LAYERS.replace("CLASS_PATH", &write_classes(dir.path())));
    let off_class = |grays: &[u8]| {
        grays
            .iter()
            .filter(|g| **g != CLASS_ONE_GRAY && **g != CLASS_TWO_GRAY)
            .count()
    };

    for z in [9, 12] {
        let (x, y) = tile_of(z, 7.3, 46.8);
        let (status, png) = get(&app, &format!("/tiles/classes/{z}/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK);
        let grays = opaque_grays(&png);
        assert!(!grays.is_empty(), "z{z} rendered nothing but nodata");
        assert_eq!(off_class(&grays), 0, "z{z} holds a blended value");
    }

    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, png) = get(&app, &format!("/tiles/blended/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(
        off_class(&opaque_grays(&png)) > 0,
        "the continuous layer blends no classes"
    );
}

#[test]
fn config_parses_every_single_input_op() {
    let config = Config::parse(EVERY_OP).unwrap();
    let named = |name: &str| {
        config
            .layers
            .iter()
            .find(|l| l.name == name)
            .unwrap_or_else(|| panic!("no layer {name}"))
    };
    assert_eq!(config.layers.len(), EVERY_OP_LAYER.len());
    assert!(named("plain").ops.is_empty());

    match &named("focal").ops[..] {
        [OpConfig::Focal { op, radius }] => {
            assert!(matches!(op, FocalOpConfig::Mean));
            assert_eq!(*radius, 2);
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &named("despeckled").ops[..] {
        [OpConfig::Despeckle(DespeckleConfig::GammaMap { radius, looks })] => {
            assert_eq!((*radius, *looks), (2, 4.4));
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &named("reclassified").ops[..] {
        [OpConfig::Reclassify { classes }] => {
            assert_eq!(classes.len(), 2);
            assert_eq!(
                (classes[0].min, classes[0].max, classes[0].value),
                (0.0, 350.0, 1.0)
            );
            assert_eq!(
                (classes[1].min, classes[1].max, classes[1].value),
                (350.0, 1000.0, 2.0)
            );
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &named("masked").ops[..] {
        [
            OpConfig::Reclassify { .. },
            OpConfig::Mask { band, valid_values },
        ] => {
            assert_eq!(*band, 0);
            assert_eq!(valid_values, &[1.0]);
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &named("rooted").ops[..] {
        [OpConfig::Unary { op }] => assert!(matches!(op, UnaryOpConfig::Sqrt)),
        other => panic!("unexpected ops: {other:?}"),
    }

    match &named("convolved").ops[..] {
        [
            OpConfig::Convolve {
                kernel,
                scales,
                offsets,
            },
        ] => {
            assert_eq!(kernel[1][1], 0.25);
            assert_eq!(kernel[0], [0.0625, 0.125, 0.0625]);
            // a convolve naming neither runs one channel through unchanged
            assert_eq!(scales, &[1.0]);
            assert_eq!(offsets, &[0.0]);
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    let gray = named("plain").gray.expect("a gray range");
    assert_eq!((gray.min, gray.max), (300.0, 400.0));
}

#[test]
fn the_shipped_example_layer_file_parses() {
    let text = include_str!("../examples/layers.toml");
    Config::parse(text).expect("the file the readme tells people to copy");
}

#[test]
fn the_example_ndvi_layer_takes_a_median_under_an_item_mask() {
    let config = Config::parse(include_str!("../examples/layers.toml")).unwrap();
    let ndvi = config
        .layers
        .iter()
        .find(|layer| layer.name == "ndvi")
        .expect("an ndvi layer");
    let search = source_of(ndvi).stac_search().expect("a stac source");
    assert_eq!(search.assets, ["red", "nir"]);
    assert_eq!(search.composite, geoplumb::elements::Composite::Median);
    assert_eq!(
        search.item_mask,
        Some(geoplumb::elements::ItemMask {
            asset: "scl".into(),
            valid_values: vec![4.0, 5.0, 6.0],
        })
    );
    assert_eq!(
        search.asset_value_kinds().unwrap(),
        [ValueKind::Continuous, ValueKind::Continuous]
    );
}

#[test]
fn the_sentinel2_median_example_masks_each_item_on_scl_before_the_median() {
    let config = Config::parse(include_str!("../../../examples/sentinel2-median.toml")).unwrap();
    let [layer] = &config.layers[..] else {
        panic!("one layer, got {}", config.layers.len());
    };
    assert_eq!(layer.name, "sentinel2-median");
    let search = source_of(layer).stac_search().expect("a stac source");
    assert_eq!(search.collection, "sentinel-2-l2a");
    assert_eq!(search.assets, ["red", "green", "blue"]);
    assert_eq!(search.composite, geoplumb::elements::Composite::Median);
    assert_eq!(
        search.item_mask,
        Some(geoplumb::elements::ItemMask {
            asset: "scl".into(),
            valid_values: vec![4.0, 5.0, 6.0],
        })
    );
    assert_eq!(
        search.datetime.as_deref(),
        Some("2025-08-01T00:00:00Z/2025-09-01T00:00:00Z")
    );
}

#[test]
fn the_sentinel1_slices_example_puts_both_slices_on_one_pixel_grid() {
    let config = Config::parse(include_str!("../../../examples/sentinel1-slices.toml")).unwrap();
    let inputs = &config.layers[1].inputs;
    assert_eq!(inputs.len(), 2);
    for input in inputs {
        let scene = input.source.sensor_scene().unwrap().unwrap();
        assert_eq!(scene.ortho.resolution, Some(10.0));
    }
}

#[test]
fn the_sentinel1_rtc_example_signs_its_files_and_converts_the_median_power_to_decibels() {
    let config = Config::parse(include_str!("../../../examples/sentinel1-rtc.toml")).unwrap();
    let [layer] = &config.layers[..] else {
        panic!("one layer, got {}", config.layers.len());
    };
    assert_eq!(layer.name, "sentinel1-rtc");
    let search = source_of(layer).stac_search().expect("a stac source");
    assert_eq!(search.collection, "sentinel-1-rtc");
    assert_eq!(search.assets, ["vv"]);
    assert_eq!(search.composite, geoplumb::elements::Composite::Median);
    assert_eq!(
        search.sas_token,
        Some(geoplumb::elements::SasTokenService {
            url: "https://planetarycomputer.microsoft.com/api/sas/v1/token/sentinel-1-rtc".into(),
            storage_host: "sentinel1euwestrtc.blob.core.windows.net".into(),
        })
    );
    let [OpConfig::Bandmath { expr, min, max }] = &layer.ops[..] else {
        panic!("one bandmath, got {:?}", layer.ops);
    };
    assert_eq!(expr, "10 * log(b0) / log(10)");
    assert_eq!((*min, *max), (-25.0, 5.0));
}

#[test]
fn a_despeckle_op_takes_the_number_its_filter_uses_and_no_other() {
    let parsed = |filter: &str| {
        Config::parse(&format!(
            "[[layer]]\nname = \"vv\"\nsource = {{ kind = \"cog\", path = \"vv.tif\" }}\n\
             gray = {{ min = 0, max = 1 }}\n[[layer.op]]\nkind = \"despeckle\"\nradius = 1\n{filter}\n"
        ))
    };
    for accepted in [
        "filter = \"lee\"\nlooks = 4.4",
        "filter = \"kuan\"\nlooks = 4.4",
        "filter = \"gammamap\"\nlooks = 4.4",
        "filter = \"frost\"\nderamp = 0.1",
    ] {
        assert!(parsed(accepted).is_ok(), "{accepted}");
    }
    for refused in [
        "filter = \"lee\"",
        "filter = \"lee\"\nlooks = 4.4\nderamp = 0.1",
        "filter = \"frost\"\nlooks = 4.4",
        "filter = \"median\"\nlooks = 4.4",
    ] {
        assert!(parsed(refused).is_err(), "{refused}");
    }
}

#[test]
fn a_unary_op_takes_its_constant_where_it_has_one() {
    let text = r#"
[[layer]]
name = "doubled"
source = { kind = "cog", path = "/a.tif" }

[[layer.op]]
kind = "unary"
op = { multiply = 2.0 }
"#;
    let config = Config::parse(text).unwrap();
    match &config.layers[0].ops[..] {
        [OpConfig::Unary { op }] => assert!(matches!(op, UnaryOpConfig::Multiply(2.0))),
        other => panic!("unexpected ops: {other:?}"),
    }
}

#[test]
fn a_reclassify_layer_has_to_name_its_own_gray_range() {
    let text = r#"
[[layer]]
name = "classes"
source = { kind = "cog", path = "/a.tif" }

[[layer.op]]
kind = "reclassify"
classes = [{ min = 0.0, max = 350.0, value = 1.0 }]
"#;
    let error = Config::parse(text).expect_err("class values have no range to stretch over");
    assert!(
        error.contains("gray"),
        "the error should name the field that is missing: {error}"
    );

    let with_range = text.replace(
        "source = { kind = \"cog\", path = \"/a.tif\" }",
        "source = { kind = \"cog\", path = \"/a.tif\" }\ngray = { min = 0.0, max = 3.0 }",
    );
    Config::parse(&with_range).expect("a named gray range makes it servable");
}

#[test]
fn config_parses_a_fan_in_layer_with_a_chain_on_each_side_of_the_join() {
    let text = r#"
[[layer]]
name = "burn_change"
fanin = { kind = "mosaic" }
gray = { min = -1.0, max = 1.0 }

[[layer.input]]
source = { kind = "cog", path = "/before.tif" }

[[layer.input.op]]
kind = "unary"
op = { multiply = 2.0 }

[[layer.input]]
source = { kind = "cog", path = "/after.tif" }

[[layer]]
name = "shaded"
fanin = { kind = "mosaic" }

[[layer.input]]
source = { kind = "cog", path = "/a.tif" }

[[layer.input]]
source = { kind = "cog", path = "/b.tif" }

[[layer.op]]
kind = "slope"
"#;
    let config = Config::parse(text).unwrap();
    let change = &config.layers[0];
    assert!(change.source.is_none());
    assert!(matches!(change.fanin, Some(FaninConfig::Mosaic)));
    assert_eq!(change.inputs.len(), 2);
    assert!(matches!(
        change.inputs[0].ops[..],
        [OpConfig::Unary {
            op: UnaryOpConfig::Multiply(2.0)
        }]
    ));
    assert!(change.inputs[1].ops.is_empty());
    // the layer's own ops are the chain after the join, not any input's
    assert!(change.ops.is_empty());
    assert!(matches!(config.layers[1].ops[..], [OpConfig::Slope { .. }]));
    assert_eq!(change.gray_range().unwrap(), (-1.0, 1.0));
    assert_eq!(config.layers[1].gray_range().unwrap(), (0.0, 90.0));
}

#[test]
fn config_parses_a_combine_layer_and_its_binary_op() {
    let text = r#"
[[layer]]
name = "difference"
fanin = { kind = "combine", op = "subtract" }
gray = { min = -100.0, max = 100.0 }

[[layer.input]]
source = { kind = "cog", path = "/a.tif" }

[[layer.input]]
source = { kind = "cog", path = "/b.tif" }
"#;
    let config = Config::parse(text).unwrap();
    assert!(matches!(
        config.layers[0].fanin,
        Some(FaninConfig::Combine {
            op: BinaryOpConfig::Subtract
        })
    ));

    for spelling in ["add", "subtract", "multiply", "divide", "min", "max"] {
        let text = text.replace("\"subtract\"", &format!("\"{spelling}\""));
        Config::parse(&text).unwrap_or_else(|e| panic!("{spelling}: {e}"));
    }
}

#[test]
fn config_parses_a_geojson_layer_burning_a_property_or_a_constant() {
    let text = r#"
[[layer]]
name = "parcels"
source = { kind = "geojson", path = "/parcels.geojson" }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "rasterize"
burn = { property = "depth" }
"#;
    let config = Config::parse(text).unwrap();
    match source_of(&config.layers[0]) {
        SourceConfig::Geojson { path } => assert_eq!(path.to_str(), Some("/parcels.geojson")),
        other => panic!("unexpected source: {other:?}"),
    }
    match &config.layers[0].ops[..] {
        [OpConfig::Rasterize { burn }] => match burn {
            BurnConfig::Property(name) => assert_eq!(name, "depth"),
            other => panic!("unexpected burn: {other:?}"),
        },
        other => panic!("unexpected ops: {other:?}"),
    }

    let constant = text.replace("{ property = \"depth\" }", "{ constant = 1.0 }");
    let config = Config::parse(&constant).unwrap();
    match &config.layers[0].ops[..] {
        [
            OpConfig::Rasterize {
                burn: BurnConfig::Constant(value),
            },
        ] => assert_eq!(*value, 1.0),
        other => panic!("unexpected ops: {other:?}"),
    }
}

#[test]
fn a_layer_that_leaves_the_gray_range_open_has_to_name_one() {
    // a rasterize leaves burned values, and a fanin carries no range across
    // the join, so both need the layer to say what to stretch over
    let cases = [
        r#"
[[layer]]
name = "parcels"
source = { kind = "geojson", path = "/parcels.geojson" }

[[layer.op]]
kind = "rasterize"
burn = { constant = 1.0 }
"#,
        r#"
[[layer]]
name = "mosaicked"
fanin = { kind = "mosaic" }

[[layer.input]]
source = { kind = "cog", path = "/a.tif" }

[[layer.input]]
source = { kind = "cog", path = "/b.tif" }
"#,
    ];
    for text in cases {
        let error = Config::parse(text).expect_err("no op fixes a range here");
        assert!(error.contains("gray"), "{error}");
        let with_range = text.replace("name = ", "gray = { min = 0.0, max = 4.0 }\nname = ");
        Config::parse(&with_range).expect("a named gray range makes it servable");
    }

    // an op after the fanin that fixes a range is the other way out
    let after_the_join = r#"
[[layer]]
name = "mosaicked"
fanin = { kind = "mosaic" }

[[layer.input]]
source = { kind = "cog", path = "/a.tif" }

[[layer.input]]
source = { kind = "cog", path = "/b.tif" }

[[layer.op]]
kind = "slope"
"#;
    let config = Config::parse(after_the_join).unwrap();
    assert_eq!(config.layers[0].gray_range().unwrap(), (0.0, 90.0));
}

#[test]
fn every_composite_spelling_reaches_the_search() {
    let cases = [
        ("\"latest\"", geoplumb::elements::Composite::Latest),
        ("\"mean\"", geoplumb::elements::Composite::Mean),
        ("\"min\"", geoplumb::elements::Composite::Min),
        ("\"max\"", geoplumb::elements::Composite::Max),
        ("\"stddev\"", geoplumb::elements::Composite::StdDev),
        ("\"count\"", geoplumb::elements::Composite::Count),
        (
            "{ percentile = 90.0 }",
            geoplumb::elements::Composite::Percentile(90.0),
        ),
    ];
    for (toml_value, want) in cases {
        let text = format!(
            r#"
[[layer]]
name = "stack"
source = {{ kind = "stac", api = "https://example.test/v1", collection = "c", assets = ["data"], bbox = [7.0, 46.3, 8.0, 46.9], composite = {toml_value} }}
"#
        );
        let config = Config::parse(&text).unwrap_or_else(|e| panic!("{toml_value}: {e}"));
        let search = source_of(&config.layers[0])
            .stac_search()
            .expect("a stac source");
        assert_eq!(search.composite, want, "{toml_value}");
    }
}

const GAP_FILLED_STAC: &str = r#"
[[layer]]
name = "gapless"
source = { kind = "stac", api = "https://example.test", collection = "s2", assets = ["red"], bbox = [7.0, 46.3, 8.0, 46.9], datetime = "2024-06-15T00:00:00Z", composite = { gapfill = { longest_gap_days = 30 } } }
gray = { min = 0.0, max = 100.0 }
"#;

#[test]
fn a_gap_fill_layer_names_one_date_and_its_longest_gap() {
    let config = Config::parse(GAP_FILLED_STAC).unwrap();
    let search = source_of(&config.layers[0]).stac_search().unwrap();
    assert_eq!(
        search.composite,
        geoplumb::elements::Composite::GapFill {
            longest_gap_days: 30,
            days_band: true,
        }
    );
    for (written, replacement, said) in [
        ("{ longest_gap_days = 30 }", "{}", "longest_gap_days"),
        ("= 30", "= 1", "longest_gap_days"),
        (
            "datetime = \"2024-06-15T00:00:00Z\", ",
            "",
            "needs a datetime",
        ),
        (
            "2024-06-15T00:00:00Z",
            "2024-06-15T00:00:00Z/2024-07-15T00:00:00Z",
            "one utc date",
        ),
    ] {
        let error = Config::parse(&GAP_FILLED_STAC.replace(written, replacement)).unwrap_err();
        assert!(error.contains(said), "{replacement}: {error}");
    }
}

#[test]
fn the_documented_gap_fill_layer_parses() {
    let reference = include_str!("../../../docs/reference.md");
    let after = &reference[reference.find("- `composite = { gapfill").unwrap()..];
    let start = after.find("```toml").unwrap() + "```toml".len();
    let example = &after[start..start + after[start..].find("```").unwrap()];
    Config::parse(example).unwrap();
}

#[test]
fn ops_that_read_every_band_refuse_the_days_band() {
    const REGION: &str = "crs = \"EPSG:32632\"\nregion = [0.0, 0.0, 1.0, 1.0]\nresolution = 10.0";
    let bandmath = "[[layer.op]]\nkind = \"bandmath\"\nexpr = \"b0\"\nmin = 0.0\nmax = 1.0\n";
    for (kind, settings) in [
        ("kmeans", format!("{REGION}\nclusters = 3")),
        ("pca", format!("{REGION}\ncomponents = 1")),
        ("mean_shift", "radius = 2\nrange = 10.0".to_string()),
        (
            "topographic_correction",
            format!(
                "dem = \"heights\"\nsun_zenith = 40.0\nsun_azimuth = 160.0\n{REGION}\n\
                 [[layer]]\nname = \"heights\"\nsource = {{ kind = \"cog\", path = \"dem.tif\" }}"
            ),
        ),
        (
            "classifier",
            "labels = { kind = \"geojson\", path = \"labels.geojson\" }\nproperty = \"class\"\n\
             crs = \"EPSG:32632\"\nresolution = 10.0"
                .to_string(),
        ),
    ] {
        let op = format!("[[layer.op]]\nkind = \"{kind}\"\n{settings}\n");
        let error = Config::parse(&format!("{GAP_FILLED_STAC}{op}")).unwrap_err();
        assert!(
            error.contains(kind) && error.contains("days_band = false"),
            "{error}"
        );
        let without_days = GAP_FILLED_STAC.replace("= 30 }", "= 30, days_band = false }");
        Config::parse(&format!("{without_days}{op}")).unwrap();
        Config::parse(&format!("{GAP_FILLED_STAC}{bandmath}{op}")).unwrap();
    }
}

#[test]
fn a_model_fanin_refuses_the_days_band() {
    let text = r#"
[[layer]]
name = "sharp"
gray = { min = 0.0, max = 1.0 }
fanin = { kind = "pansharpen" }

[[layer.input]]
source = { kind = "cog", path = "pan.tif" }

[[layer.input]]
source = { kind = "stac", api = "https://example.test", collection = "s2", assets = ["red"], bbox = [7.0, 46.3, 8.0, 46.9], datetime = "2024-06-15T00:00:00Z", composite = { gapfill = { longest_gap_days = 30 } } }
"#;
    let error = Config::parse(text).unwrap_err();
    assert!(error.contains("days_band = false"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_gap_filled_layer_with_a_ramp_serves_one_date_and_refuses_several() {
    let hosted = std::sync::Arc::new(std::sync::RwLock::new(hosted_dem(dem_cog(), "\"dem\"")));
    let scene = hosted_file::host(hosted).await;
    let bbox = [
        ORIGIN_X,
        ORIGIN_Y - H as f64 * CELL,
        ORIGIN_X + W as f64 * CELL,
        ORIGIN_Y,
    ];
    let found = serde_json::json!({ "features": [{
        "id": "scene",
        "bbox": bbox,
        "properties": { "datetime": "2024-06-15T10:00:00Z", "proj:epsg": 4326 },
        "assets": { "data": { "href": scene } }
    }] })
    .to_string();
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let search = Router::new().route(
        "/search",
        axum::routing::get(move || std::future::ready(found.clone())),
    );
    tokio::spawn(async move { axum::serve(listener, search).await.unwrap() });
    let dir = tempfile::tempdir().unwrap();
    let colors = dir.path().join("colors.txt");
    std::fs::write(&colors, "300 0 0 255\n700 255 0 0\n").unwrap();
    let text = format!(
        r#"
[[layer]]
name = "gapless"
source = {{ kind = "stac", api = "{api}", collection = "c", assets = ["data"], bbox = {bbox:?}, datetime = "2024-06-15T00:00:00Z", composite = {{ gapfill = {{ longest_gap_days = 30 }} }} }}
ramp = "{}"
"#,
        colors.display().to_string().replace('\\', "/")
    );
    let app = tokio::task::spawn_blocking(move || app(&text))
        .await
        .unwrap();
    let (x, y) = tile_of(12, 7.3, 46.8);
    let tile = format!("/tiles/gapless/12/{x}/{y}.png");
    let one_day = "2024-06-15T00:00:00Z/2024-06-16T00:00:00Z";
    assert_eq!(
        get(&app, &format!("{tile}?t={one_day}")).await.0,
        StatusCode::OK
    );
    let two_days = "2024-06-15T00:00:00Z/2024-06-17T00:00:00Z";
    let (status, body) = get(&app, &format!("{tile}?t={two_days}")).await;
    let message = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains("one utc date"), "{message}");
}

#[test]
fn config_rejects_files_it_cannot_serve() {
    let cases = [
        ("not toml at all {{{", "syntax"),
        ("", "no layers"),
        (
            r#"[[layer]]
name = "a"
source = { kind = "wcs", url = "x" }"#,
            "unknown source kind",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "cog", path = "/a.tif" }
[[layer.op]]
kind = "contours""#,
            "op outside the supported set",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "cog", path = "/a.tif" }
[[layer.op]]
kind = "hillshade"
azimuth = 315.0"#,
            "op missing a field",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "cog", path = "/a.tif" }
[[layer]]
name = "a"
source = { kind = "cog", path = "/b.tif" }"#,
            "duplicate names",
        ),
        (
            r#"[[layer]]
name = "a/b"
source = { kind = "cog", path = "/a.tif" }"#,
            "name is not a path segment",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "stac", api = "x", collection = "c", assets = [], bbox = [0.0, 0.0, 1.0, 1.0] }"#,
            "stac source with no assets",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "cog", path = "/a.tif" }
colour = "blue""#,
            "unknown layer field",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "cog", path = "/a.tif" }
fanin = { kind = "combine", op = "subtract" }
[[layer.input]]
source = { kind = "cog", path = "/b.tif" }"#,
            "a source beside inputs",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "cog", path = "/a.tif" }
[[layer.input]]
source = { kind = "cog", path = "/b.tif" }"#,
            "a source beside inputs with no fanin",
        ),
        (
            r#"[[layer]]
name = "a"
fanin = { kind = "mosaic" }"#,
            "a fanin with no inputs",
        ),
        (
            r#"[[layer]]
name = "a"
gray = { min = 0.0, max = 1.0 }
[[layer.input]]
source = { kind = "cog", path = "/a.tif" }
[[layer.input]]
source = { kind = "cog", path = "/b.tif" }"#,
            "inputs with no fanin",
        ),
        (
            r#"[[layer]]
name = "a"
fanin = { kind = "combine", op = "subtract" }
gray = { min = 0.0, max = 1.0 }
[[layer.input]]
source = { kind = "cog", path = "/a.tif" }"#,
            "combine with one input",
        ),
        (
            r#"[[layer]]
name = "a"
fanin = { kind = "mosaic" }
gray = { min = 0.0, max = 1.0 }
[[layer.input]]
source = { kind = "cog", path = "/a.tif" }"#,
            "mosaic with one input",
        ),
        (
            r#"[[layer]]
name = "a"
fanin = { kind = "nearest" }
gray = { min = 0.0, max = 1.0 }
[[layer.input]]
source = { kind = "cog", path = "/a.tif" }
[[layer.input]]
source = { kind = "cog", path = "/b.tif" }"#,
            "unknown fanin kind",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "las", path = "/a.las", crs = 3857 }
gray = { min = 0.0, max = 1.0 }"#,
            "a las layer with no idw",
        ),
        (
            r#"[[layer]]
name = "a"
source = { kind = "las", path = "/a.las" }
gray = { min = 0.0, max = 1.0 }
[[layer.op]]
kind = "idw""#,
            "a las source with no crs",
        ),
    ];
    for (text, why) in cases {
        assert!(Config::parse(text).is_err(), "{why} should not have parsed");
    }
}

#[test]
fn config_parses_a_gpkg_layer() {
    let config = Config::parse(&gpkg_layer_file("/parcels.gpkg")).unwrap();
    match source_of(&config.layers[0]) {
        SourceConfig::Gpkg { path, table, crs } => {
            assert_eq!(path.to_str(), Some("/parcels.gpkg"));
            assert_eq!(table.as_deref(), Some(gpkg_fixture::TABLE));
            assert_eq!(
                crs.as_ref().map(|crs| &crs.0),
                Some(&geoplumb::Crs::wgs84())
            );
        }
        other => panic!("unexpected source: {other:?}"),
    }
}

#[test]
fn the_t_parameter_is_an_rfc3339_interval_or_nothing() {
    assert_eq!(parse_time(None).unwrap(), None);
    let t = parse_time(Some("2024-06-01T00:00:00Z/2024-07-01T00:00:00Z"))
        .unwrap()
        .expect("an interval");
    assert_eq!(t.end_ms - t.start_ms, 30 * 86_400_000);
    assert!(parse_time(Some("2024-07-01T00:00:00Z/2024-06-01T00:00:00Z")).is_err());
    assert!(parse_time(Some("2024-06-01T00:00:00Z")).is_err());
    assert!(parse_time(Some("last summer")).is_err());
    assert!(parse_time(Some("")).is_err());
}

#[tokio::test]
async fn health_and_layers_describe_the_service() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&cog_layer_file(dir.path()));

    let (status, body) = get(&app, "/health").await;
    assert_eq!(status, StatusCode::OK);
    let health: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(health["status"], "ok");

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layers.as_array().unwrap().len(), 1);
    assert_eq!(layers[0]["name"], "dem");
    assert_eq!(layers[0]["source"], "cog");
    // a cog layer has no collection and no time of its own, and the keys
    // are present so a client does not have to guess
    assert!(layers[0]["collection"].is_null());
    assert!(layers[0]["default_datetime"].is_null());
    assert!(layers[0]["temporal_extent"].is_null());
}

#[tokio::test]
async fn a_tile_renders_at_any_time_and_a_bad_one_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&cog_layer_file(dir.path()));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let (status, png) = get(&app, &format!("/tiles/dem/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");
    let opaque = opaque_pixels(&png);
    assert!(opaque > 0, "the tile rendered nothing but nodata");

    // the layer's source has no time axis, so both instants serve the
    // same tile, and neither is an error
    for t in [
        "2024-06-01T00:00:00Z/2024-07-01T00:00:00Z",
        "2020-01-01T00:00:00Z/2021-01-01T00:00:00Z",
    ] {
        let (status, timed) = get(&app, &format!("/tiles/dem/12/{x}/{y}.png?t={t}")).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(opaque_pixels(&timed), opaque);
    }

    let (status, body) = get(&app, &format!("/tiles/dem/12/{x}/{y}.png?t=yesterday")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let message = String::from_utf8(body).unwrap();
    assert!(
        message.contains("t parameter"),
        "a rejection should name the parameter: {message}"
    );
}

#[tokio::test]
async fn every_op_renders_a_tile_and_the_pixels_show_it_ran() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&every_op_layer_file(dir.path()));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let mut grays: HashMap<&str, Vec<u8>> = HashMap::new();
    for name in EVERY_OP_LAYER {
        let (status, png) = get(&app, &format!("/tiles/{name}/12/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n", "{name}");
        let opaque = opaque_grays(&png);
        assert!(!opaque.is_empty(), "{name} rendered nothing but nodata");
        grays.insert(name, opaque);
    }

    let distinct = |name: &str| grays[name].iter().collect::<HashSet<_>>().len();
    assert!(
        distinct("plain") > 10,
        "the untransformed dem is a smooth ramp, not {} values",
        distinct("plain")
    );

    // reclassify collapses that ramp onto its two class values, and its
    // categorical output reprojects and resamples without blending them
    let classed = grays["reclassified"]
        .iter()
        .filter(|g| **g == CLASS_ONE_GRAY || **g == CLASS_TWO_GRAY)
        .count();
    assert!(
        grays["reclassified"].contains(&CLASS_ONE_GRAY)
            && grays["reclassified"].contains(&CLASS_TWO_GRAY),
        "both classes should reach the tile"
    );
    assert_eq!(
        classed,
        grays["reclassified"].len(),
        "a pixel sits off a class value"
    );

    // the mask keeps class one and drops class two, so it renders a strict
    // subset of the same layer without it
    assert!(
        grays["masked"].len() < grays["reclassified"].len(),
        "the mask dropped nothing"
    );
    assert!(
        !grays["masked"].contains(&CLASS_TWO_GRAY),
        "class two survived the mask"
    );

    // sqrt of a 300 to 400 dem lands in the 17 to 20 range the layer
    // stretches over, so the tile is neither all black nor all white
    assert!(distinct("rooted") > 10);
    assert_ne!(grays["rooted"], grays["plain"]);

    // both are smoothings of the dem, so they stay in its range and differ
    // from it pixel by pixel
    assert_ne!(grays["focal"], grays["plain"]);
    assert_ne!(grays["convolved"], grays["plain"]);
    assert_eq!(grays["focal"].len(), grays["plain"].len());
    assert_eq!(grays["convolved"].len(), grays["plain"].len());
}

#[tokio::test]
async fn a_fan_in_layer_renders_the_tile_its_inputs_add_up_to() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&FAN_IN.replace("COG_PATH", &write_dem(dir.path())));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let mut grays: HashMap<&str, Vec<u8>> = HashMap::new();
    for name in ["plain", "mosaicked", "dropped"] {
        let (status, png) = get(&app, &format!("/tiles/{name}/12/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        let opaque = opaque_grays(&png);
        assert!(!opaque.is_empty(), "{name} rendered nothing but nodata");
        grays.insert(name, opaque);
    }

    // a mosaic of the dem against itself is the dem, first input winning
    // every pixel
    assert_eq!(grays["mosaicked"].len(), grays["plain"].len());
    for (i, (a, b)) in grays["mosaicked"].iter().zip(&grays["plain"]).enumerate() {
        assert!(
            a.abs_diff(*b) <= 1,
            "pixel {i}: mosaicked {a} against plain {b}"
        );
    }

    // the second input is the same dem lifted 50 m, so the combine leaves
    // -50 everywhere the dem has a value
    assert_eq!(grays["dropped"].len(), grays["plain"].len());
    for (i, g) in grays["dropped"].iter().enumerate() {
        assert_eq!(*g, DROPPED_GRAY, "pixel {i}");
    }
}

#[tokio::test]
async fn a_geojson_layer_burns_its_features_into_the_tile() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&GEOJSON.replace("GEOJSON_PATH", &write_parcels(dir.path())));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let (status, png) = get(&app, &format!("/tiles/parcels/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&png);
    // the two parcels cover the tile between them
    assert!(grays.len() > 60_000, "only {} pixels burned", grays.len());
    assert!(grays.contains(&SHALLOW_GRAY), "the 1.0 parcel is missing");
    assert!(grays.contains(&DEEP_GRAY), "the 3.0 parcel is missing");
    // rasterize output is categorical, so the seam between them reprojects
    // without blending the two depths
    let burned = grays
        .iter()
        .filter(|g| **g == SHALLOW_GRAY || **g == DEEP_GRAY)
        .count();
    assert_eq!(burned, grays.len(), "a pixel sits off a parcel depth");
}

#[tokio::test]
async fn a_gpkg_layer_burns_its_features_into_the_tile() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&gpkg_layer_file(&write_parcels_gpkg(dir.path())));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let (status, png) = get(&app, &format!("/tiles/parcels/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&png);
    assert!(grays.len() > 60_000, "only {} pixels burned", grays.len());
    assert!(grays.contains(&SHALLOW_GRAY), "the 1.0 parcel is missing");
    assert!(grays.contains(&DEEP_GRAY), "the 3.0 parcel is missing");
    let burned = grays
        .iter()
        .filter(|g| **g == SHALLOW_GRAY || **g == DEEP_GRAY)
        .count();
    assert_eq!(burned, grays.len(), "a pixel sits off a parcel depth");

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layers[0]["source"], "gpkg", "{layers}");
}

fn write_parcels_shapefile(dir: &Path) -> String {
    let path = dir.join("parcels.shp");
    let table = TableWriterBuilder::new()
        .add_numeric_field("depth".try_into().unwrap(), 8, 2)
        .add_character_field("zone".try_into().unwrap(), 16);
    let mut writer = shapefile::Writer::from_path(&path, table).unwrap();
    for (min_lon, max_lon, depth, zone) in [(7.25, 7.35, 1.0, "shallow"), (7.35, 7.45, 3.0, "deep")]
    {
        let ring = box_ring(min_lon, PARCEL_MIN_LAT, max_lon, PARCEL_MAX_LAT)
            .into_iter()
            .map(|[x, y]| shapefile::Point::new(x, y))
            .collect();
        let mut record = Record::default();
        record.insert("depth".into(), FieldValue::Numeric(Some(depth)));
        record.insert("zone".into(), FieldValue::Character(Some(zone.into())));
        writer
            .write_shape_and_record(&shapefile::Polygon::new(PolygonRing::Outer(ring)), &record)
            .unwrap();
    }
    drop(writer);
    path.display().to_string().replace('\\', "/")
}

const SHAPEFILE: &str = r#"
[[layer]]
name = "parcels"
source = { kind = "shapefile", path = "SHAPEFILE_PATH", crs = 4326 }
gray = { min = 0.0, max = 4.0 }

[[layer.op]]
kind = "rasterize"
burn = { property = "depth" }
"#;

#[tokio::test]
async fn a_shapefile_layer_burns_its_features_into_the_tile() {
    let dir = tempfile::tempdir().unwrap();
    let layer_file = SHAPEFILE.replace("SHAPEFILE_PATH", &write_parcels_shapefile(dir.path()));
    let app = app(&layer_file);
    let (x, y) = tile_of(12, 7.3, 46.8);

    let (status, png) = get(&app, &format!("/tiles/parcels/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&png);
    assert!(grays.len() > 60_000, "only {} pixels burned", grays.len());
    assert!(grays.contains(&SHALLOW_GRAY), "the 1.0 parcel is missing");
    assert!(grays.contains(&DEEP_GRAY), "the 3.0 parcel is missing");

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layers[0]["source"], "shapefile", "{layers}");
}

const CSV_POINTS: &str = r#"
[[layer]]
name = "sites"
source = { kind = "csv", path = "CSV_PATH", x = "lon", y = "lat", crs = 4326 }

[[layer.op]]
kind = "vec_filter"
where = "count = 3"
"#;

#[tokio::test]
async fn a_csv_layer_filters_on_an_integer_column_and_serves_points_as_mvt() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sites.csv");
    std::fs::write(
        &path,
        "name,lon,lat,count\npier,7.30,46.80,3\ndock,7.31,46.80,7\nbuoy,7.32,46.80,3\n",
    )
    .unwrap();
    let csv = path.display().to_string().replace('\\', "/");
    let app = app(&CSV_POINTS.replace("CSV_PATH", &csv));
    let (x, y) = tile_of(12, 7.31, 46.80);

    let (status, body) = get(&app, &format!("/tiles/sites/12/{x}/{y}.mvt")).await;
    assert_eq!(status, StatusCode::OK);
    let layer = decoded_layer(&body, "sites");
    let mut names: Vec<String> = Vec::new();
    for feature in &layer.features {
        assert_eq!(
            feature.attributes.get("count"),
            Some(&AttributeValue::Integer(3))
        );
        let TileGeometry::Points(points) = &feature.geometry else {
            panic!("not points: {:?}", feature.geometry);
        };
        assert_eq!(points.len(), 1);
        match feature.attributes.get("name") {
            Some(AttributeValue::String(name)) => names.push(name.clone()),
            other => panic!("name is {other:?}"),
        }
    }
    names.sort();
    assert_eq!(names, ["buoy", "pier"]);

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layers[0]["source"], "csv", "{layers}");
}

#[tokio::test]
async fn every_vector_op_changes_the_features_the_rasterize_burns() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&vec_ops_layer_file(dir.path()));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let mut grays: HashMap<&str, Vec<u8>> = HashMap::new();
    for name in [
        "parcels", "filtered", "renamed", "dropped", "filled", "computed", "clipped",
    ] {
        let (status, png) = get(&app, &format!("/tiles/{name}/12/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        grays.insert(name, opaque_grays(&png));
    }

    // the filter keeps the shallow zone, so the deep parcel's half of the
    // tile burns nothing
    assert!(!grays["filtered"].is_empty());
    assert!(
        !grays["filtered"].contains(&DEEP_GRAY),
        "the deep parcel survived the filter"
    );
    assert!(grays["filtered"].contains(&SHALLOW_GRAY));
    assert!(grays["filtered"].len() < grays["parcels"].len());

    // the rename is what the rasterize's `elevation` finds, so the layer
    // renders exactly what burning `depth` unrenamed does
    assert_eq!(grays["renamed"], grays["parcels"]);

    // dropping `depth` leaves the rasterize nothing to read, and a feature
    // without the property is skipped
    assert!(
        grays["dropped"].is_empty(),
        "{} pixels burned without the property",
        grays["dropped"].len()
    );

    // every feature carries the schema's added value, so the tile is uniform
    assert_eq!(grays["filled"].len(), grays["parcels"].len());
    for (i, g) in grays["filled"].iter().enumerate() {
        assert_eq!(*g, FILL_GRAY, "pixel {i}");
    }

    // the computed `level` copies `depth`, so it burns what `depth` does
    assert_eq!(grays["computed"], grays["parcels"]);

    // the boundary stops at 7.32, inside the tile, and holds only shallow
    // parcel, so the clip drops the rest
    assert!(!grays["clipped"].is_empty());
    assert!(grays["clipped"].len() < grays["parcels"].len());
    assert!(
        !grays["clipped"].contains(&DEEP_GRAY),
        "the clip left features past its boundary"
    );
}

#[test]
fn config_parses_every_vector_op() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::parse(&vec_ops_layer_file(dir.path())).unwrap();
    let ops_of = |name: &str| {
        &config
            .layers
            .iter()
            .find(|l| l.name == name)
            .unwrap_or_else(|| panic!("no layer {name}"))
            .ops
    };

    match &ops_of("filtered")[..] {
        [
            OpConfig::VecFilter { where_clause },
            OpConfig::Rasterize { .. },
        ] => assert_eq!(where_clause, "zone = 'shallow'"),
        other => panic!("unexpected ops: {other:?}"),
    }

    match &ops_of("renamed")[..] {
        [
            OpConfig::VecSchema {
                drop, rename, add, ..
            },
            OpConfig::Rasterize { .. },
        ] => {
            assert_eq!(rename["depth"], "elevation");
            assert!(drop.is_empty());
            assert!(add.is_empty());
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &ops_of("dropped")[..] {
        [OpConfig::VecSchema { drop, .. }, OpConfig::Rasterize { .. }] => {
            assert_eq!(drop, &["depth"]);
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &ops_of("filled")[..] {
        [OpConfig::VecSchema { add, .. }, OpConfig::Rasterize { .. }] => {
            assert_eq!(add["fill"], 2.5);
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &ops_of("computed")[..] {
        [
            OpConfig::VecExpression { expressions },
            OpConfig::Rasterize { .. },
        ] => {
            assert_eq!(expressions["level"], "$prop.depth");
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &ops_of("clipped")[..] {
        [OpConfig::VecClip { boundary }, OpConfig::Rasterize { .. }] => {
            assert!(boundary.ends_with("boundary.geojson"), "{boundary:?}");
        }
        other => panic!("unexpected ops: {other:?}"),
    }
}

#[test]
fn a_vec_expression_measuring_geometry_fails_at_startup() {
    let dir = tempfile::tempdir().unwrap();
    let text = vec_ops_layer_file(dir.path()).replace("\"$prop.depth\"", "\"$area\"");
    let config = Config::parse(&text).unwrap();
    let error = match Layer::build_all(config, 64 << 20, None, None) {
        Ok(_) => panic!("a tile fragment measured its area"),
        Err(error) => error,
    };
    assert!(error.contains("column 'level'"), "{error}");
}

#[test]
fn a_clip_boundary_that_is_not_polygonal_is_named_at_parse() {
    let dir = tempfile::tempdir().unwrap();
    let line = serde_json::json!({
        "type": "LineString",
        "coordinates": [[7.2, 46.7], [7.4, 46.9]],
    })
    .to_string();
    let text = format!(
        r#"
[[layer]]
name = "clipped"
source = {{ kind = "geojson", path = "{}" }}
gray = {{ min = 0.0, max = 4.0 }}

[[layer.op]]
kind = "vec_clip"
boundary = "{}"

[[layer.op]]
kind = "rasterize"
burn = {{ property = "depth" }}
"#,
        write_parcels(dir.path()),
        write_geojson(dir.path(), "line.geojson", line),
    );
    let error = Config::parse(&text).expect_err("a linestring bounds no area");
    assert!(error.contains("polygon"), "{error}");
    assert!(error.contains("linestring"), "{error}");

    let missing = text.replace("line.geojson", "absent.geojson");
    Config::parse(&missing).expect_err("a boundary file that is not there");
}

#[test]
fn an_idw_radius_that_bounds_no_neighbourhood_is_named_at_parse() {
    let dir = tempfile::tempdir().unwrap();
    for radius in ["0.0", "-5.0", "nan"] {
        let text = las_layer_file(dir.path()).replace(
            "kind = \"idw\"\n",
            &format!("kind = \"idw\"\nradius_px = {radius}\n"),
        );
        let error = Config::parse(&text).expect_err("a radius that bounds no neighbourhood");
        assert!(error.contains("radius_px"), "{error}");
    }
}

#[tokio::test]
async fn a_las_layer_reads_laz_as_it_reads_las() {
    let dir = tempfile::tempdir().unwrap();
    let las = las_layer_file(dir.path());
    let mut compressed = std::fs::File::create(dir.path().join("heights.laz")).unwrap();
    write_laz(&heights_cloud(), &mut compressed).unwrap();
    let laz = las.replace("heights.las", "heights.laz");
    assert_ne!(las, laz);

    let (x, y) = tile_of(12, 7.3, 46.8);
    let tile = format!("/tiles/heights/12/{x}/{y}.png");
    let (status, from_laz) = get(&app(&laz), &tile).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(from_laz, get(&app(&las), &tile).await.1);
}

#[tokio::test]
async fn a_spline_layer_draws_the_slope_its_points_lie_on() {
    let dir = tempfile::tempdir().unwrap();
    let (tile_x, tile_y) = tile_of(12, 7.3, 46.8);
    let (min_x, min_y, max_x, _) = tile_bounds(12, tile_x, tile_y);
    // 30 at the tile's west edge, 270 at its east edge
    let height = |x: f64| 30.0 + 240.0 * (x - min_x) / (max_x - min_x);
    // points 300 m apart, from 1500 m outside the tile
    let along = |start: f64| (0..45).map(move |step| start - 1500.0 + 300.0 * f64::from(step));
    let points = along(min_y)
        .flat_map(|y| along(min_x).map(move |x| Point3::new(x, y, height(x))))
        .collect();
    let mut las = Vec::new();
    write_las(&PointCloud::from_points(points), &mut las).unwrap();
    let path = dir.path().join("slope.las");
    std::fs::write(&path, las).unwrap();
    let layer = format!(
        r#"
[[layer]]
name = "slope"
source = {{ kind = "las", path = "{}", crs = 3857 }}
gray = {{ min = 0.0, max = 300.0 }}

[[layer.op]]
kind = "spline"
resolution = 30.0
"#,
        path.display().to_string().replace('\\', "/")
    );
    let tile = format!("/tiles/slope/12/{tile_x}/{tile_y}.png");
    let (status, png) = get(&app(&layer), &tile).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&png);
    assert_eq!(grays.len(), 256 * 256);
    for (index, gray) in grays.iter().enumerate() {
        let share = ((index % 256) as f64 + 0.5) / 256.0;
        let expected = 255.0 * (30.0 + 240.0 * share) / 300.0;
        assert!(
            (f64::from(*gray) - expected).abs() <= 1.0,
            "pixel {index}: {gray} not {expected}"
        );
    }

    for (field, value) in [("tension", "0.0"), ("smoothing", "-1.0")] {
        let refused = Config::parse(&format!("{layer}{field} = {value}\n")).unwrap_err();
        assert!(refused.contains(field), "{refused}");
    }

    let region = [
        min_x + 3000.0,
        min_y + 3000.0,
        min_x + 6000.0,
        min_y + 6000.0,
    ];
    let area = format!("work_area = {{ crs = 3857, region = {region:?}, resolution = 30.0 }}");
    let with_area = layer.replacen("\n\n[[layer.op]]", &format!("\n{area}\n\n[[layer.op]]"), 1);
    let drained = format!("{with_area}\n[[layer.op]]\nkind = \"flow_direction\"\n");
    let uri = format!("/tiles/slope/12/{tile_x}/{tile_y}.tif");
    let codes = tile_band(&app(&drained), &uri).await;
    let codes: Vec<f64> = codes.into_iter().filter(|code| code.is_finite()).collect();
    // the ground falls to the west, code 16
    let west = codes.iter().filter(|code| **code == 16.0).count();
    assert!(
        codes.len() > 1000 && west > codes.len() * 9 / 10,
        "{west} of {}",
        codes.len()
    );
}

#[tokio::test]
async fn a_contour_layer_in_degrees_becomes_heights_on_its_work_area() {
    let dir = tempfile::tempdir().unwrap();
    let (tile_x, tile_y) = tile_of(13, 7.3, 46.8);
    // 1 m higher for each 0.001 degrees to the east, with contours that bend 6 m to both sides every 500 m
    let bend = |latitude: f64| 0.000_08 * (latitude * std::f64::consts::TAU / 0.0045).sin();
    let features: Vec<serde_json::Value> = (0..14)
        .map(|step| {
            let height = f64::from(step) * 10.0;
            let line: Vec<[f64; 2]> = (0..=2000)
                .map(|step| 46.7 + f64::from(step) * 0.0001)
                .map(|latitude| [7.23 + height / 1000.0 + bend(latitude), latitude])
                .collect();
            serde_json::json!({
                "type": "Feature",
                "properties": { "elev": height },
                "geometry": { "type": "LineString", "coordinates": line },
            })
        })
        .collect();
    let collection = serde_json::json!({ "type": "FeatureCollection", "features": features });
    let path = write_geojson(dir.path(), "contours.geojson", collection.to_string());
    let layer = format!(
        r#"
[[layer]]
name = "heights"
source = {{ kind = "geojson", path = "{path}" }}
gray = {{ min = 0.0, max = 130.0 }}
work_area = {{ crs = 32632, region = [365000, 5177000, 380000, 5190000], resolution = 30.0 }}

[[layer.op]]
kind = "heights_from_contours"
property = "elev"
"#
    );
    let uri = format!("/tiles/heights/13/{tile_x}/{tile_y}.tif");
    let heights = tile_band(&app(&layer), &uri).await;
    assert_eq!(heights.len(), 256 * 256);
    let (min_x, min_y, max_x, max_y) = tile_bounds(13, tile_x, tile_y);
    let earth = 6_378_137.0;
    let mut compared = 0;
    for (index, height) in heights.iter().enumerate() {
        let share = |count: usize| (count as f64 + 0.5) / 256.0;
        let x = min_x + share(index % 256) * (max_x - min_x);
        let y = max_y - share(index / 256) * (max_y - min_y);
        let longitude = (x / earth).to_degrees();
        let latitude = (2.0 * (y / earth).exp().atan() - std::f64::consts::FRAC_PI_2).to_degrees();
        let expected = (longitude - 7.23 - bend(latitude)) * 1000.0;
        // the bends fade between two contours, which are 760 m apart
        let from_contour = (expected / 10.0 - (expected / 10.0).round()).abs() * 10.0;
        if from_contour < 0.4 {
            compared += 1;
            assert!(
                (height - expected).abs() < 0.04,
                "pixel {index}: {height} not {expected}"
            );
        }
    }
    assert!(compared > 2000, "{compared}");

    let without_area = layer.lines().filter(|line| !line.starts_with("work_area"));
    let without_area: Vec<&str> = without_area.collect();
    let config = Config::parse(&without_area.join("\n")).unwrap();
    let refused = Layer::build_all(config, 64 << 20, None, None)
        .err()
        .unwrap();
    assert!(refused.contains("needs a work_area"), "{refused}");
}

#[tokio::test]
async fn a_las_layer_grids_its_points_into_the_tile() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&las_layer_file(dir.path()));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let mut grays: HashMap<&str, Vec<u8>> = HashMap::new();
    for name in ["heights", "sparse", "pinpoint"] {
        let (status, png) = get(&app, &format!("/tiles/{name}/12/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{name}");
        grays.insert(name, opaque_grays(&png));
    }

    // the cloud is flat and covers the whole tile, so the idw defaults
    // grid it into that one height everywhere
    assert!(
        grays["heights"].len() > 60_000,
        "only {} pixels gridded",
        grays["heights"].len()
    );
    for (i, g) in grays["heights"].iter().enumerate() {
        assert_eq!(*g, HEIGHT_GRAY, "pixel {i}");
    }

    // the default radius reaches tens of points, so a min_points of 1000
    // leaves the tile nodata but for the handful of cells a point sits on,
    // which take their height whatever min_points says
    assert!(
        grays["sparse"].len() * 100 < grays["heights"].len(),
        "{} of {} pixels reached 1000 points",
        grays["sparse"].len(),
        grays["heights"].len()
    );

    // a quarter-pixel radius is under the point spacing, so only the cells
    // that happen to sit next to a point get a value
    assert!(!grays["pinpoint"].is_empty());
    assert!(
        grays["pinpoint"].len() * 2 < grays["heights"].len(),
        "{} of {} pixels found a point within a quarter of a pixel",
        grays["pinpoint"].len(),
        grays["heights"].len()
    );

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layers[0]["source"], "las");
    assert!(layers[0]["temporal_extent"].is_null());
}

#[tokio::test]
async fn a_copc_layer_grids_its_points_into_the_tile() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&copc_layer_file(dir.path()));
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, png) = get(&app, &format!("/tiles/copc-heights/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&png);
    assert!(grays.len() > 60_000, "only {} pixels gridded", grays.len());
    for (i, g) in grays.iter().enumerate() {
        assert_eq!(*g, HEIGHT_GRAY, "pixel {i}");
    }

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(layers[0]["source"], "copc");
}

#[test]
fn a_copc_source_names_exactly_one_of_path_and_url() {
    let both = COPC.replace(
        "path = \"COPC_PATH\"",
        "path = \"/data/heights.copc.laz\", url = \"http://127.0.0.1:1/heights.copc.laz\"",
    );
    let neither = COPC.replace("path = \"COPC_PATH\", ", "");
    for text in [both, neither] {
        let error = Config::parse(&text).expect_err("a copc source needs one location");
        assert!(error.contains("layer copc-heights"), "{error}");
        assert!(error.contains("exactly one of path and url"), "{error}");
    }
}

#[test]
fn a_copc_layer_without_a_crs_takes_it_from_the_file() {
    let dir = tempfile::tempdir().unwrap();
    // heights_las carries no crs, so the converted file's wkt crs record is empty
    let text = copc_layer_file(dir.path()).replace(", crs = 3857", "");
    let config = Config::parse(&text).expect("a copc source parses without a crs");
    let error = match Layer::build_all(config, 64 << 20, None, None) {
        Ok(_) => panic!("a copc file without a wkt crs built without a crs"),
        Err(error) => error,
    };
    assert!(error.contains("heights.copc.laz"), "{error}");
    assert!(error.contains("pass a crs"), "{error}");
}

#[test]
fn a_layer_file_crs_is_an_epsg_number_or_any_crs_text() {
    let lambert_wkt = r#"PROJCS["Custom Lambert",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Lambert_Conformal_Conic_2SP"],PARAMETER["standard_parallel_1",31.5],PARAMETER["standard_parallel_2",47.25],PARAMETER["latitude_of_origin",39],PARAMETER["central_meridian",-91.75],PARAMETER["false_easting",0],PARAMETER["false_northing",0],UNIT["metre",1]]"#;
    let lambert_projjson = geoplumb::Crs::parse(lambert_wkt)
        .unwrap()
        .definition()
        .to_string();
    let named = [
        ("3857".to_string(), Some(3857), Some("EPSG:3857")),
        ("\"EPSG:3857\"".to_string(), Some(3857), Some("EPSG:3857")),
        (format!("'''{lambert_wkt}'''"), None, Some("Custom Lambert")),
        (
            format!("'''{lambert_projjson}'''"),
            None,
            Some("Custom Lambert"),
        ),
        (
            "'+proj=lcc +lat_1=31.5 +lat_2=47.25 +lat_0=39 +lon_0=-91.75 +datum=WGS84 +units=m'"
                .to_string(),
            None,
            None,
        ),
    ];
    let layer_file = |crs: &str| {
        format!(
            "[[layer]]\nname = \"heights\"\ngray = {{ min = 0.0, max = 1.0 }}\n\
             [layer.source]\nkind = \"las\"\npath = \"/a.las\"\ncrs = {crs}\n\
             [[layer.op]]\nkind = \"idw\"\n"
        )
    };
    for (crs, epsg, display) in named {
        let config = Config::parse(&layer_file(&crs)).unwrap_or_else(|e| panic!("{crs}: {e}"));
        let SourceConfig::Las { crs: parsed, .. } = source_of(&config.layers[0]) else {
            panic!("{crs} parsed as another source");
        };
        assert_eq!(parsed.0.epsg(), epsg, "{crs}");
        if let Some(display) = display {
            assert_eq!(parsed.0.to_string(), display, "{crs}");
        }
    }
    let error = Config::parse(&layer_file("\"no crs\"")).expect_err("text that is no crs parsed");
    assert!(
        error.contains("EPSG:<code>, WKT, PROJJSON or a PROJ string"),
        "{error}"
    );
}

#[test]
fn config_parses_a_las_source_and_the_idw_over_it() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::parse(&las_layer_file(dir.path())).unwrap();
    match source_of(&config.layers[0]) {
        SourceConfig::Las { path, crs } => {
            assert!(path.ends_with("heights.las"), "{path:?}");
            assert_eq!(crs.0, geoplumb::Crs::web_mercator());
        }
        other => panic!("unexpected source: {other:?}"),
    }
    assert!(source_of(&config.layers[0]).stac_search().is_none());

    // an idw naming no field takes every one of the element's defaults
    match &config.layers[0].ops[..] {
        [
            OpConfig::Idw {
                power,
                radius_px,
                min_points,
            },
        ] => {
            assert_eq!(*power, None);
            assert_eq!(*radius_px, None);
            assert_eq!(*min_points, None);
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    match &config.layers[2].ops[..] {
        [
            OpConfig::Idw {
                power,
                radius_px,
                min_points,
            },
        ] => {
            assert_eq!(*power, Some(3.0));
            assert_eq!(*radius_px, Some(0.25));
            assert_eq!(*min_points, None);
        }
        other => panic!("unexpected ops: {other:?}"),
    }
}

#[test]
fn an_idw_layer_has_to_name_its_own_gray_range() {
    let text = r#"
[[layer]]
name = "heights"
source = { kind = "las", path = "/a.las", crs = 3857 }

[[layer.op]]
kind = "idw"
"#;
    let error = Config::parse(text).expect_err("interpolated heights have no range of their own");
    assert!(error.contains("gray"), "{error}");

    let with_range = text.replace(
        "[[layer.op]]",
        "gray = { min = 0.0, max = 300.0 }\n\n[[layer.op]]",
    );
    Config::parse(&with_range).expect("a named gray range makes it servable");
}

fn las_grid_layer(grid_fields: &str) -> String {
    format!(
        "[[layer]]\nname = \"heights\"\ngray = {{ min = 0.0, max = 1.0 }}\n\
         source = {{ kind = \"las\", path = \"/a.las\", crs = 3857 }}\n\
         [[layer.op]]\nkind = \"grid\"\n{grid_fields}"
    )
}

#[test]
fn a_grid_op_grids_a_las_layer_with_gdal_grid_defaults() {
    let config = Config::parse(&las_grid_layer(
        "algorithm = \"invdistnn\"\nradius_pixels = 3.0\n",
    ))
    .unwrap();
    match &config.layers[0].ops[..] {
        [
            OpConfig::Grid(GridConfig::Invdistnn {
                power,
                smoothing_pixels,
                radius_pixels,
                maximum_points,
                minimum_points,
            }),
        ] => {
            assert_eq!(*power, 2.0);
            assert_eq!(*smoothing_pixels, 0.0);
            assert_eq!(*radius_pixels, 3.0);
            assert_eq!(*maximum_points, 12);
            assert_eq!(*minimum_points, 0);
        }
        other => panic!("unexpected ops: {other:?}"),
    }

    for fields in [
        "algorithm = \"invdist\"\n",
        "algorithm = \"nearest\"\nx_radius_pixels = 1.5\ny_radius_pixels = 1.5\n",
        "algorithm = \"average\"\nx_radius_pixels = 2.0\ny_radius_pixels = 1.0\nangle_degrees = 30.0\n",
        "algorithm = \"linear\"\nradius_pixels = 0.0\n",
    ] {
        Config::parse(&las_grid_layer(fields)).unwrap_or_else(|e| panic!("{fields}: {e}"));
    }
}

#[test]
fn a_grid_op_with_a_search_that_bounds_nothing_is_named_at_parse() {
    let cases = [
        (
            "algorithm = \"nearest\"\nx_radius_pixels = 0.0\ny_radius_pixels = 1.0\n",
            "x_radius_pixels",
        ),
        (
            "algorithm = \"average\"\nx_radius_pixels = 1.0\ny_radius_pixels = nan\n",
            "y_radius_pixels",
        ),
        (
            "algorithm = \"invdistnn\"\nradius_pixels = -2.0\n",
            "radius_pixels",
        ),
        (
            "algorithm = \"invdistnn\"\nradius_pixels = 2.0\nmaximum_points = 0\n",
            "maximum_points",
        ),
        (
            "algorithm = \"linear\"\nradius_pixels = -1.0\n",
            "radius_pixels",
        ),
        (
            "algorithm = \"linear\"\nradius_pixels = 1.0\ntriangulation_margin_pixels = 0.0\n",
            "triangulation_margin_pixels",
        ),
        (
            "algorithm = \"invdist\"\nradius_pixels = 0.0\n",
            "radius_pixels",
        ),
        (
            "algorithm = \"nearest\"\nx_radius_pixels = 1.0\n",
            "y_radius_pixels",
        ),
        ("algorithm = \"cubic\"\n", "cubic"),
    ];
    for (fields, named) in cases {
        let error = Config::parse(&las_grid_layer(fields)).expect_err(fields);
        assert!(error.contains(named), "{fields}: {error}");
    }
}

const CONTOURS: &str = r#"
[[layer]]
name = "contour-lines"
source = { kind = "cog", path = "COG_PATH" }

[[layer.op]]
kind = "contours"
interval = 10.0
"#;

#[tokio::test]
async fn a_layer_ending_in_contours_serves_its_lines_as_mvt() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&CONTOURS.replace("COG_PATH", &write_dem(dir.path())));
    let (x, y) = tile_of(12, 7.3, 46.8);

    let (status, body) = get(&app, &format!("/tiles/contour-lines/12/{x}/{y}.mvt")).await;
    assert_eq!(status, StatusCode::OK);
    let layer = decoded_layer(&body, "contour-lines");
    assert!(layer.features.len() >= 2, "{:?}", layer.features);
    for feature in &layer.features {
        assert!(
            matches!(feature.geometry, TileGeometry::Lines(_)),
            "{:?}",
            feature.geometry
        );
        match feature.attributes.get("elevation") {
            Some(AttributeValue::Number(elevation)) => {
                assert_eq!(elevation % 10.0, 0.0, "elevation {elevation}")
            }
            Some(AttributeValue::Integer(elevation)) => {
                assert_eq!(elevation % 10, 0, "elevation {elevation}")
            }
            other => panic!("elevation is {other:?}"),
        }
    }

    let (status, _) = get(&app, &format!("/tiles/contour-lines/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[test]
fn chains_ending_in_features_parse_without_gray_and_burned_ones_need_it() {
    let text = r#"
[[layer]]
name = "classes-as-polygons"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.op]]
kind = "reclassify"
classes = [
    { min = 0.0, max = 350.0, value = 1.0 },
    { min = 350.0, max = 1000.0, value = 2.0 },
]

[[layer.op]]
kind = "polygonize"

[[layer]]
name = "point-heights-as-contours"
source = { kind = "las", path = "/data/points.las", crs = 3857 }

[[layer.op]]
kind = "idw"

[[layer.op]]
kind = "contours"
interval = 10.0

[[layer]]
name = "mosaic-as-contours"
fanin = { kind = "mosaic" }

[[layer.input]]
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.input]]
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.op]]
kind = "contours"
interval = 10.0
"#;
    let config = Config::parse(text).unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(config.layers.len(), 3);

    let burned = r#"
[[layer]]
name = "burned-contours"
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.op]]
kind = "contours"
interval = 10.0

[[layer.op]]
kind = "rasterize"
burn = { property = "elevation" }
"#;
    let error = Config::parse(burned).expect_err("burned contours carry no range");
    assert!(error.contains("gray"), "{error}");
}

const VIEWSHED: &str = r#"
[[layer]]
name = "seen"
source = { kind = "cog", path = "COG_PATH" }

[[layer.op]]
kind = "viewshed"
observer = [7.3, 46.8]
height = 2.0
radius = 0.05
"#;

#[tokio::test]
async fn a_viewshed_layer_serves_only_hidden_and_visible() {
    let dir = tempfile::tempdir().unwrap();
    let text = VIEWSHED.replace("COG_PATH", &write_dem(dir.path()));
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, png) = get(&app(&text), &format!("/tiles/seen/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&png);
    assert!(
        !grays.is_empty(),
        "the tile around the observer is all nodata"
    );
    assert!(grays.iter().all(|g| *g == 0 || *g == 255), "{grays:?}");

    let config = Config::parse(&text).unwrap();
    assert_eq!(config.layers[0].gray_range().unwrap(), (0.0, 1.0));
    match &config.layers[0].ops[..] {
        [
            OpConfig::Viewshed {
                observer,
                height,
                radius,
            },
        ] => assert_eq!(
            (observer.longitude, observer.latitude, *height, *radius),
            (7.3, 46.8, 2.0, 0.05)
        ),
        other => panic!("unexpected ops: {other:?}"),
    }
}

#[tokio::test]
async fn layers_publishes_a_fan_in_and_a_geojson_layer_by_what_they_read() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "{}{}",
        FAN_IN.replace("COG_PATH", &write_dem(dir.path())),
        GEOJSON.replace("GEOJSON_PATH", &write_parcels(dir.path()))
    );
    let app = app(&text);

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let named = |name: &str| {
        layers
            .as_array()
            .unwrap()
            .iter()
            .find(|l| l["name"] == name)
            .unwrap_or_else(|| panic!("no layer {name}"))
            .clone()
    };
    assert_eq!(named("mosaicked")["source"], "composite");
    assert!(named("mosaicked")["collection"].is_null());
    assert!(named("mosaicked")["default_datetime"].is_null());
    assert_eq!(named("parcels")["source"], "geojson");
    // features burned into pixels serve as a raster
    assert_eq!(named("parcels")["kind"], "raster");
    assert!(named("parcels")["collection"].is_null());
    assert!(named("parcels")["temporal_extent"].is_null());
}

fn onnx_fixture(name: &str) -> String {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../geoplumb/tests/onnx_fixture")
        .join(name)
        .display()
        .to_string()
        .replace('\\', "/")
}

fn onnx_layer_file(dem: &str) -> String {
    let model = onnx_fixture("box_sum.onnx");
    format!(
        r#"
[[layer]]
name = "ridges"
source = {{ kind = "cog", path = "{dem}" }}
gray = {{ min = 0.0, max = 1.0 }}

[[layer.op]]
kind = "onnx"
model = "{model}"
provider = "cpu"
output = "classes"
threshold = 0.5
mean = [500.0]
std = [100.0]
halo = 1
overlap = 4
resolution = {CELL}
"#
    )
}

#[cfg(not(feature = "onnx"))]
#[test]
fn an_onnx_layer_fails_to_parse_without_the_feature() {
    let message = Config::parse(&onnx_layer_file("/data/dem.tif")).unwrap_err();
    assert!(message.contains("layer ridges"), "{message}");
    assert!(message.contains("onnx feature"), "{message}");
}

#[cfg(feature = "onnx")]
#[tokio::test]
async fn an_onnx_layer_serves_its_classes_as_a_tile() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::parse(&onnx_layer_file(&write_dem(dir.path()))).unwrap();
    let layers = match Layer::build_all(config, 64 << 20, None, None) {
        Ok(layers) => layers,
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_ONNX").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_ONNX is set: {e}")
        }
        Err(e) if e.to_string().contains("loading onnxruntime") => return,
        Err(e) => panic!("{e}"),
    };
    let app = router(layers, None);
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, body) = get(&app, &format!("/tiles/ridges/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&body);
    assert!(!grays.is_empty());
    assert!(grays.iter().all(|g| *g == 0 || *g == 255), "{grays:?}");
}

#[cfg(all(feature = "onnx", not(feature = "cuda")))]
#[test]
fn a_cuda_onnx_layer_fails_to_parse_without_the_feature() {
    let text =
        onnx_layer_file("/data/dem.tif").replace("provider = \"cpu\"", "provider = \"cuda\"");
    let message = Config::parse(&text).unwrap_err();
    assert!(message.contains("layer ridges"), "{message}");
    assert!(message.contains("cuda feature"), "{message}");
}

#[cfg(feature = "cuda")]
#[tokio::test]
async fn a_cuda_onnx_layer_serves_the_tile_the_cpu_layer_serves() {
    let dir = tempfile::tempdir().unwrap();
    // box sums of nine values normalized to plus or minus 2
    let cpu_text = onnx_layer_file(&write_dem(dir.path()))
        .replace(
            "gray = { min = 0.0, max = 1.0 }",
            "gray = { min = -18.0, max = 18.0 }",
        )
        .replace("output = \"classes\"", "output = \"values\"")
        .replace("threshold = 0.5\n", "");
    let cuda_text = cpu_text.replace("provider = \"cpu\"", "provider = \"cuda\"");
    let cuda_config = Config::parse(&cuda_text).unwrap();
    let opened =
        geoplumb_server::open_cuda_graphs(&cuda_config.layers, 64 << 20).and_then(|cuda_graphs| {
            Layer::build_all(cuda_config, 64 << 20, None, cuda_graphs.as_ref())
        });
    let cuda_layers = match opened {
        Ok(layers) => layers,
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_CUDA").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_CUDA is set: {e}")
        }
        Err(_) => return,
    };
    let cpu_layers =
        Layer::build_all(Config::parse(&cpu_text).unwrap(), 64 << 20, None, None).unwrap();
    let (x, y) = tile_of(12, 7.3, 46.8);
    let path = format!("/tiles/ridges/12/{x}/{y}.png");
    let (cuda_status, cuda_body) = get(&router(cuda_layers, None), &path).await;
    let (cpu_status, cpu_body) = get(&router(cpu_layers, None), &path).await;
    assert_eq!((cuda_status, cpu_status), (StatusCode::OK, StatusCode::OK));
    let (on_cuda, on_cpu) = (opaque_grays(&cuda_body), opaque_grays(&cpu_body));
    assert_eq!(on_cuda.len(), on_cpu.len());
    let distinct: std::collections::BTreeSet<u8> = on_cpu.iter().copied().collect();
    assert!(distinct.len() > 10, "the tile has only grays {distinct:?}");
    for (i, (a, b)) in on_cuda.iter().zip(&on_cpu).enumerate() {
        assert!(
            a.abs_diff(*b) <= 1,
            "pixel {i}: cuda gray {a} against cpu {b}"
        );
    }
}

#[test]
fn an_onnx_threshold_needs_classes_output() {
    let text =
        onnx_layer_file("/data/dem.tif").replace("output = \"classes\"", "output = \"values\"");
    let message = Config::parse(&text).unwrap_err();
    assert!(message.contains("threshold"), "{message}");
}

fn boxes_layer_file(dem: &str) -> String {
    let model = onnx_fixture("boxes.onnx");
    format!(
        r#"
[[layer]]
name = "boxes"
source = {{ kind = "cog", path = "{dem}" }}

[[layer.op]]
kind = "onnx"
model = "{model}"
provider = "cpu"
output = "boxes"
box_outputs = {{ boxes = "boxes", scores = "scores", labels = "labels" }}
threshold = 0.5
mean = [500.0]
std = [100.0]
halo = 2
overlap = 0
resolution = {CELL}
"#
    )
}

#[cfg(feature = "onnx")]
fn built_or_skipped(text: &str) -> Option<Router> {
    let config = Config::parse(text).unwrap();
    match Layer::build_all(config, 64 << 20, None, None) {
        Ok(layers) => Some(router(layers, None)),
        Err(e) if std::env::var("GEOPLUMB_REQUIRE_ONNX").is_ok_and(|value| value == "1") => {
            panic!("GEOPLUMB_REQUIRE_ONNX is set: {e}")
        }
        Err(e) if e.to_string().contains("loading onnxruntime") => None,
        Err(e) => panic!("{e}"),
    }
}

#[cfg(feature = "onnx")]
#[tokio::test]
async fn an_onnx_fanin_feeds_each_input_to_its_model_input() {
    let dir = tempfile::tempdir().unwrap();
    let bands = dir.path().join("bands.tif");
    std::fs::write(&bands, banded_dem_cog()).unwrap();
    let bands = bands.display().to_string().replace('\\', "/");
    let dem = write_dem(dir.path());
    let model = onnx_fixture("two_inputs.onnx");
    let text = format!(
        r#"
[[layer]]
name = "pair"
gray = {{ min = -300.0, max = 300.0 }}
fanin = {{ kind = "onnx", model = "{model}", provider = "cpu", output = "values", mean = [500.0, 500.0, 1500.0], std = [100.0, 100.0, 100.0], halo = 2, overlap = 0, resolution = {CELL} }}

[[layer.input]]
source = {{ kind = "cog", path = "{dem}" }}

[[layer.input]]
source = {{ kind = "cog", path = "{bands}" }}
"#
    );
    let Some(app) = built_or_skipped(&text) else {
        return;
    };
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, body) = get(&app, &format!("/tiles/pair/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let distinct: std::collections::BTreeSet<u8> = opaque_grays(&body).into_iter().collect();
    assert!(distinct.len() > 10, "the tile has only grays {distinct:?}");
}

#[cfg(feature = "onnx")]
#[tokio::test]
async fn an_onnx_boxes_layer_serves_the_kept_boxes_as_vector_tiles() {
    let dir = tempfile::tempdir().unwrap();
    let Some(app) = built_or_skipped(&boxes_layer_file(&write_dem(dir.path()))) else {
        return;
    };
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, body) = get(&app, &format!("/tiles/boxes/12/{x}/{y}.mvt")).await;
    assert_eq!(status, StatusCode::OK);
    let layer = decoded_layer(&body, "boxes");
    assert!(!layer.features.is_empty());
    for feature in &layer.features {
        let class = feature.attributes.get("class");
        assert!(
            matches!(
                class,
                Some(AttributeValue::Integer(1)) | Some(AttributeValue::Integer(4))
            ),
            "{class:?}"
        );
    }
}

#[cfg(feature = "onnx")]
#[tokio::test]
async fn an_onnx_boxes_layer_with_masks_serves_the_mask_outlines() {
    let dir = tempfile::tempdir().unwrap();
    let text = boxes_layer_file(&write_dem(dir.path()))
        .replace(&onnx_fixture("boxes.onnx"), &onnx_fixture("instances.onnx"))
        .replace(
            "labels = \"labels\" }",
            "labels = \"labels\", masks = \"masks\" }",
        );
    let Some(app) = built_or_skipped(&text) else {
        return;
    };
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, body) = get(&app, &format!("/tiles/boxes/12/{x}/{y}.mvt")).await;
    assert_eq!(status, StatusCode::OK);
    let layer = decoded_layer(&body, "boxes");
    let two_piece_masks = layer.features.iter().filter(|feature| {
        let TileGeometry::Polygons(polygons) = &feature.geometry else {
            panic!("an instance is polygons, got {:?}", feature.geometry);
        };
        feature.attributes.get("class") == Some(&AttributeValue::Integer(2)) && polygons.len() == 2
    });
    assert!(two_piece_masks.count() > 0);
}

#[test]
fn onnx_boxes_need_their_outputs_and_a_threshold() {
    let text = boxes_layer_file("/data/dem.tif");
    let without_outputs = text.replace(
        "box_outputs = { boxes = \"boxes\", scores = \"scores\", labels = \"labels\" }\n",
        "",
    );
    let message = Config::parse(&without_outputs).unwrap_err();
    assert!(message.contains("box_outputs"), "{message}");
    let without_threshold = text.replace("threshold = 0.5\n", "");
    let message = Config::parse(&without_threshold).unwrap_err();
    assert!(message.contains("threshold"), "{message}");
}

fn lifted_dem_cog(lift: f64) -> Vec<u8> {
    let values = dem_values().iter().map(|v| v + lift).collect();
    let raster = Raster::from_vec(W, H, values, CELL, f64::NAN).unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &cog_params(), &mut buf).unwrap();
    buf.into_inner()
}

fn write_lifted_dem(path: &Path, lift: f64) {
    let staged = path.with_extension("staged");
    std::fs::write(&staged, lifted_dem_cog(lift)).unwrap();
    // reloads that read a file in the middle of a write get half a cog
    std::fs::rename(&staged, path).unwrap();
}

#[tokio::test]
async fn a_polled_cog_layer_serves_the_rewritten_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("radar.tif");
    write_lifted_dem(&path, 0.0);
    let text = format!(
        r#"
[[layer]]
name = "radar"
source = {{ kind = "cog", path = "{}", poll_seconds = 1 }}
gray = {{ min = 0.0, max = 2000.0 }}
"#,
        path.display().to_string().replace('\\', "/")
    );
    let layers = Layer::build_all(Config::parse(&text).unwrap(), 64 << 20, None, None).unwrap();
    for refresh in layers.iter().filter_map(Layer::source_refresh) {
        tokio::spawn(refresh);
    }
    let app = router(layers, None);
    let (x, y) = tile_of(12, 7.3, 46.8);
    let uri = format!("/tiles/radar/12/{x}/{y}.png");
    let mean_gray = |body: &[u8]| {
        let grays = opaque_grays(body);
        grays.iter().map(|g| f64::from(*g)).sum::<f64>() / grays.len() as f64
    };
    let (_, before) = get(&app, &uri).await;
    write_lifted_dem(&path, 1000.0);
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let (status, after) = get(&app, &uri).await;
    assert_eq!(status, StatusCode::OK);
    let lift = mean_gray(&after) - mean_gray(&before);
    assert!((lift - 127.5).abs() < 2.0, "the mean gray moved by {lift}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_polled_cog_url_layer_serves_the_replaced_file() {
    let hosted = std::sync::Arc::new(std::sync::RwLock::new(hosted_file::HostedFile {
        bytes: lifted_dem_cog(0.0),
        etag: "\"first\"".into(),
        honors_if_match: true,
    }));
    let url = hosted_file::host(hosted.clone()).await;
    let text = format!(
        r#"
[[layer]]
name = "radar"
source = {{ kind = "cog", url = "{url}", poll_seconds = 1 }}
gray = {{ min = 0.0, max = 2000.0 }}
"#
    );
    // tokio panics when RemoteRange blocks on its runtime from inside this one
    let layers = tokio::task::spawn_blocking(move || {
        Layer::build_all(Config::parse(&text).unwrap(), 64 << 20, None, None).unwrap()
    })
    .await
    .unwrap();
    for refresh in layers.iter().filter_map(Layer::source_refresh) {
        tokio::spawn(refresh);
    }
    let app = router(layers, None);
    let (x, y) = tile_of(12, 7.3, 46.8);
    let uri = format!("/tiles/radar/12/{x}/{y}.png");
    let mean_gray = |body: &[u8]| {
        let grays = opaque_grays(body);
        grays.iter().map(|g| f64::from(*g)).sum::<f64>() / grays.len() as f64
    };
    let (_, before) = get(&app, &uri).await;
    *hosted.write().unwrap() = hosted_file::HostedFile {
        bytes: lifted_dem_cog(1000.0),
        etag: "\"second\"".into(),
        honors_if_match: true,
    };
    tokio::time::sleep(std::time::Duration::from_millis(2500)).await;
    let (status, after) = get(&app, &uri).await;
    assert_eq!(status, StatusCode::OK);
    let lift = mean_gray(&after) - mean_gray(&before);
    assert!((lift - 127.5).abs() < 2.0, "the mean gray moved by {lift}");
}

#[test]
fn a_cog_polled_every_zero_seconds_fails_to_parse() {
    let message = Config::parse(
        r#"
[[layer]]
name = "radar"
source = { kind = "cog", path = "/data/radar.tif", poll_seconds = 0 }
"#,
    )
    .unwrap_err();
    assert!(message.contains("poll_seconds"), "{message}");
}

const POLLED_STAC: &str = r#"
[[layer]]
name = "scenes"
source = { kind = "stac", api = "https://example.test", collection = "dem", assets = ["data"], bbox = [7.0, 46.3, 8.0, 46.9], poll_seconds = 600 }
gray = { min = 0.0, max = 3000.0 }
"#;

#[test]
fn a_stac_layer_takes_poll_seconds_above_zero() {
    let layers = Config::parse(POLLED_STAC).unwrap().layers;
    assert_eq!(layers[0].poll_seconds(&layers), Some(600));
    assert!(source_of(&layers[0]).stac_search().unwrap().polled);

    let unpolled = Config::parse(&POLLED_STAC.replace(", poll_seconds = 600", "")).unwrap();
    assert!(!source_of(&unpolled.layers[0]).stac_search().unwrap().polled);

    let message = Config::parse(&POLLED_STAC.replace("600", "0")).unwrap_err();
    assert!(message.contains("poll_seconds"), "{message}");
}

/// the gray range the two-band layer stretches band 0 over, the dem's own
/// range across the rendered tile
const BANDED_GRAY: (f64, f64) = (300.0, 400.0);

fn read_tif(bytes: &[u8]) -> (BandedRaster, GeoTiffMetadata) {
    let reader = CogReader::open(bytes).expect("terrano reads back what it wrote");
    let base = &reader.levels()[0];
    let bands = reader
        .read_window_bands(0, 0, 0, base.width, base.height)
        .unwrap();
    (bands, reader.meta().unwrap().clone())
}

#[tokio::test]
async fn the_same_tile_is_served_as_png_or_as_geotiff() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("bands.tif");
    std::fs::write(&path, banded_dem_cog()).unwrap();
    let text = format!(
        r#"
[[layer]]
name = "bands"
source = {{ kind = "cog", path = "{}" }}
gray = {{ min = {}, max = {} }}
"#,
        path.display().to_string().replace('\\', "/"),
        BANDED_GRAY.0,
        BANDED_GRAY.1,
    );
    let app = app(&text);
    let (x, y) = tile_of(12, 7.3, 46.8);

    // the suffixless path stays png, as does the one naming it
    let (status, bare_type, bare) = get_typed(&app, &format!("/tiles/bands/12/{x}/{y}")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bare_type, "image/png");
    let (status, png_type, png) = get_typed(&app, &format!("/tiles/bands/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(png_type, "image/png");
    assert_eq!(bare, png);

    let (status, tif_type, tif) = get_typed(&app, &format!("/tiles/bands/12/{x}/{y}.tif")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(tif_type, "image/tiff");

    let (bands, meta) = read_tif(&tif);
    assert_eq!(bands.band_count(), 2, "the second band did not survive");
    assert_eq!(bands.width(), 256);
    assert_eq!(bands.height(), 256);

    // the tile is reprojected before it is encoded, so the geotiff carries
    // the web mercator corner and pixel size of the tile that was asked for
    let (min_x, _, max_x, max_y) = tile_bounds(12, x, y);
    let pixel = (max_x - min_x) / 256.0;
    assert_eq!(meta.geo_keys.epsg(), Some(3857));
    assert!((meta.origin_x - min_x).abs() < pixel, "{}", meta.origin_x);
    assert!((meta.origin_y - max_y).abs() < pixel, "{}", meta.origin_y);
    assert!((meta.pixel_width - pixel).abs() < pixel / 100.0);
    assert!((meta.pixel_height - pixel).abs() < pixel / 100.0);

    // both bands warped together, so the lift between them is what it was
    // in the source file
    let base = bands.band(0).unwrap().data();
    let lifted = bands.band(1).unwrap().data();
    let mut checked = 0;
    for (i, (v, w)) in base.iter().zip(lifted).enumerate() {
        if !v.is_finite() {
            continue;
        }
        assert!(
            (w - v - BAND_LIFT).abs() < 1e-6,
            "pixel {i}: {v} against {w}"
        );
        checked += 1;
    }
    assert!(checked > 60_000, "only {checked} pixels held a value");

    // the png is the same chunk's band 0 stretched to gray, so the two
    // encodings agree pixel by pixel
    let pixels = png_pixels(&png);
    assert_eq!(pixels.len(), base.len());
    let span = BANDED_GRAY.1 - BANDED_GRAY.0;
    for (i, ((gray, alpha), v)) in pixels.iter().zip(base).enumerate() {
        if !v.is_finite() {
            assert_eq!(*alpha, 0, "pixel {i} is nodata in the geotiff");
            continue;
        }
        assert_eq!(*alpha, 255, "pixel {i}");
        let want = (((v - BANDED_GRAY.0) / span).clamp(0.0, 1.0) * 255.0).round() as u8;
        assert_eq!(*gray, want, "pixel {i} holds {v}");
    }
}

fn hosted_dem(bytes: Vec<u8>, etag: &str) -> hosted_file::HostedFile {
    hosted_file::HostedFile {
        bytes,
        etag: etag.into(),
        honors_if_match: true,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cog_layer_over_a_url_serves_the_tile_of_the_same_file_on_disk() {
    let hosted = std::sync::Arc::new(std::sync::RwLock::new(hosted_dem(dem_cog(), "\"dem\"")));
    let url = hosted_file::host(hosted).await;

    let dir = tempfile::tempdir().unwrap();
    let on_disk = cog_layer_file(dir.path());
    let over_url = on_disk.replace(
        &format!("path = \"{}\"", write_dem(dir.path())),
        &format!("url = \"{url}\""),
    );
    assert!(over_url.contains("url = "), "{over_url}");
    // tokio panics when RemoteRange blocks on its runtime from inside this one
    let url_app = tokio::task::spawn_blocking(move || app(&over_url))
        .await
        .unwrap();
    let path_app = app(&on_disk);

    let (x, y) = tile_of(12, 7.3, 46.8);
    let uri = format!("/tiles/dem/12/{x}/{y}.png");
    let (status, from_url) = get(&url_app, &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert!(opaque_pixels(&from_url) > 0, "the tile rendered nothing");
    assert_eq!(from_url, get(&path_app, &uri).await.1);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_cog_layer_over_a_url_fails_tiles_once_the_file_is_replaced() {
    let hosted = std::sync::Arc::new(std::sync::RwLock::new(hosted_dem(
        lifted_dem_cog(0.0),
        "\"first\"",
    )));
    let url = hosted_file::host(hosted.clone()).await;
    let text = format!(
        r#"
[[layer]]
name = "dem"
source = {{ kind = "cog", url = "{url}" }}
gray = {{ min = 0.0, max = 2000.0 }}
"#
    );
    // tokio panics when RemoteRange blocks on its runtime from inside this one
    let app = tokio::task::spawn_blocking(move || app(&text))
        .await
        .unwrap();
    let (x, y) = tile_of(12, 7.3, 46.8);
    assert_eq!(
        get(&app, &format!("/tiles/dem/12/{x}/{y}.png")).await.0,
        StatusCode::OK
    );

    *hosted.write().unwrap() = hosted_dem(lifted_dem_cog(1000.0), "\"second\"");
    let (x, y) = tile_of(12, 7.55, 46.65);
    let (status, body) = get(&app, &format!("/tiles/dem/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::INTERNAL_SERVER_ERROR);
    let message = String::from_utf8_lossy(&body);
    assert!(message.contains("changed since it was opened"), "{message}");
}

#[test]
fn a_cog_source_names_exactly_one_of_path_and_url() {
    let both = "[[layer]]\nname = \"dem\"\nsource = { kind = \"cog\", path = \"/data/dem.tif\", url = \"http://127.0.0.1:1/dem.tif\" }\n";
    let neither = "[[layer]]\nname = \"dem\"\nsource = { kind = \"cog\" }\n";
    for text in [both, neither] {
        let error = Config::parse(text).expect_err("a cog source needs one location");
        assert!(error.contains("exactly one of path and url"), "{error}");
    }
}

#[tokio::test]
async fn malformed_tile_requests_are_rejected_not_rendered() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&cog_layer_file(dir.path()));

    let cases = [
        ("/tiles/nope/12/2131/1443.png", StatusCode::NOT_FOUND),
        ("/tiles/dem/12/2131/north.png", StatusCode::BAD_REQUEST),
        ("/tiles/dem/12/2131/north.tif", StatusCode::BAD_REQUEST),
        // past the zoom cap, where the tile arithmetic stops working
        ("/tiles/dem/40/0/0.png", StatusCode::BAD_REQUEST),
        // inside the cap but outside the zoom's tile grid
        ("/tiles/dem/2/9/0.png", StatusCode::BAD_REQUEST),
        ("/tiles/dem/zoom/0/0.png", StatusCode::BAD_REQUEST),
    ];
    for (uri, expected) in cases {
        let (status, _) = get(&app, uri).await;
        assert_eq!(status, expected, "{uri}");
    }
}

const NETCDF_AND_GRIB: &str = r#"
[[layer]]
name = "sst"
source = { kind = "netcdf", path = "/data/sst.nc", variable = "sst", datetime = "2024-01-01T00:00:00Z/2024-01-02T00:00:00Z", select = { zlev = 0 } }

[[layer]]
name = "t2m"
source = { kind = "grib", path = "/data/gsm.grib2", message = 5 }
"#;

#[test]
fn config_parses_netcdf_and_grib_layers() {
    let config = Config::parse(NETCDF_AND_GRIB).unwrap();
    match source_of(&config.layers[0]) {
        SourceConfig::Netcdf {
            variable, select, ..
        } => {
            assert_eq!(variable, "sst");
            assert_eq!(select.get("zlev"), Some(&0));
        }
        other => panic!("expected a netcdf source, got {other:?}"),
    }
    match source_of(&config.layers[1]) {
        SourceConfig::Grib { message, .. } => assert_eq!(*message, 5),
        other => panic!("expected a grib source, got {other:?}"),
    }
}

#[test]
fn netcdf_and_grib_layers_refuse_a_bad_datetime_and_message_zero() {
    let bad_datetime = NETCDF_AND_GRIB.replace("2024-01-02T00:00:00Z", "tomorrow");
    let message = Config::parse(&bad_datetime).unwrap_err();
    assert!(message.contains("layer sst"), "{message}");
    assert!(message.contains("datetime"), "{message}");
    let zero = NETCDF_AND_GRIB.replace("message = 5", "message = 0");
    let message = Config::parse(&zero).unwrap_err();
    assert!(message.contains("layer t2m"), "{message}");
    assert!(message.contains("count from 1"), "{message}");
}

const VECTOR_LAYERS: &str = r#"
[[layer]]
name = "parcel-features"
source = { kind = "geojson", path = "GEOJSON_PATH" }

[[layer]]
name = "shallow-features"
source = { kind = "geojson", path = "GEOJSON_PATH" }

[[layer.op]]
kind = "vec_filter"
where = "zone = 'shallow'"
"#;

fn vector_layer_file(dir: &Path) -> String {
    VECTOR_LAYERS.replace("GEOJSON_PATH", &write_parcels(dir))
}

const MVT_EXTENT: f64 = 4096.0;
const MVT_BUFFER: f64 = 64.0;

fn tile_units(z: u8, x: u32, y: u32, lon: f64, lat: f64) -> [f64; 2] {
    let radius = HALF_WORLD / std::f64::consts::PI;
    let mercator_x = lon.to_radians() * radius;
    let mercator_y = (std::f64::consts::FRAC_PI_4 + lat.to_radians() / 2.0)
        .tan()
        .ln()
        * radius;
    let (min_x, min_y, max_x, max_y) = tile_bounds(z, x, y);
    [
        (mercator_x - min_x) / (max_x - min_x) * MVT_EXTENT,
        (max_y - mercator_y) / (max_y - min_y) * MVT_EXTENT,
    ]
}

fn decoded_layer(body: &[u8], name: &str) -> VectorLayer {
    let tile = decode_tile(body).expect("an mvt tile");
    assert_eq!(tile.layers.len(), 1, "{:?}", tile.layers);
    tile.layer(name)
        .unwrap_or_else(|| panic!("no mvt layer {name}"))
        .clone()
}

fn zones(layer: &VectorLayer) -> Vec<String> {
    let mut zones: Vec<String> = layer
        .features
        .iter()
        .map(|feature| match feature.attributes.get("zone") {
            Some(AttributeValue::String(zone)) => zone.clone(),
            other => panic!("zone is {other:?}"),
        })
        .collect();
    zones.sort();
    zones
}

fn exterior_bounds(geometry: &TileGeometry) -> [f64; 4] {
    let TileGeometry::Polygons(polygons) = geometry else {
        panic!("not a polygon: {geometry:?}");
    };
    let mut bounds = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for vertex in polygons.iter().flat_map(|polygon| &polygon.exterior) {
        let (x, y) = (f64::from(vertex[0]), f64::from(vertex[1]));
        bounds = [
            bounds[0].min(x),
            bounds[1].min(y),
            bounds[2].max(x),
            bounds[3].max(y),
        ];
    }
    bounds
}

fn assert_near(got: f64, want: f64, what: &str) {
    // jung-mvt rounds coordinates to whole tile units
    assert!((got - want).abs() <= 1.0, "{what}: {got} against {want}");
}

#[tokio::test]
async fn a_vector_layer_serves_its_filtered_features_as_mvt() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&vector_layer_file(dir.path()));
    // the tile holding the shallow parcel's north east corner
    let (x, y) = tile_of(12, 7.3, 46.83);

    let (status, content_type, body) =
        get_typed(&app, &format!("/tiles/parcel-features/12/{x}/{y}.mvt")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(content_type, "application/vnd.mapbox-vector-tile");
    let whole = decoded_layer(&body, "parcel-features");
    assert_eq!(zones(&whole), ["deep", "shallow"]);

    let uri = format!("/tiles/shallow-features/12/{x}/{y}.mvt");
    let (status, body) = get(&app, &uri).await;
    assert_eq!(status, StatusCode::OK);
    let filtered = decoded_layer(&body, "shallow-features");
    assert_eq!(zones(&filtered), ["shallow"]);
    let feature = &filtered.features[0];
    assert_eq!(
        feature.attributes.get("depth"),
        Some(&AttributeValue::Number(1.0))
    );

    // the parcel runs past the tile west and south, so those sides stop
    // at the buffer, and its east and north edges fall inside the tile
    let [min_x, min_y, max_x, max_y] = exterior_bounds(&feature.geometry);
    let [east, north] = tile_units(12, x, y, 7.35, 46.85);
    assert!(east > 0.0 && east < MVT_EXTENT && north > 0.0 && north < MVT_EXTENT);
    assert_near(min_x, -MVT_BUFFER, "west edge");
    assert_near(max_x, east, "east edge");
    assert_near(min_y, north, "north edge");
    assert_near(max_y, MVT_EXTENT + MVT_BUFFER, "south edge");

    let (status, timed) = get(
        &app,
        &format!("{uri}?t=2024-06-01T00:00:00Z/2024-07-01T00:00:00Z"),
    )
    .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(timed, body);
    let (status, _) = get(&app, &format!("{uri}?t=yesterday")).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
}

#[tokio::test]
async fn a_polygon_split_across_engine_chunks_comes_back_as_one_feature() {
    let dir = tempfile::tempdir().unwrap();
    let region = serde_json::json!({
        "type": "Feature",
        "properties": { "name": "region" },
        "geometry": {
            "type": "Polygon",
            "coordinates": [box_ring(6.9, 46.4, 7.7, 47.1)],
        },
    });
    let path = write_geojson(dir.path(), "region.geojson", region.to_string());
    let text = format!(
        r#"
[[layer]]
name = "region"
source = {{ kind = "geojson", path = "{path}" }}
"#
    );
    let app = app(&text);
    // at z10 the pull snaps to ladder level 1 over the 55 m vertex spacing, 28 km chunks under a 39 km tile
    let (x, y) = tile_of(10, 7.3, 46.75);

    let (status, body) = get(&app, &format!("/tiles/region/10/{x}/{y}.mvt")).await;
    assert_eq!(status, StatusCode::OK);
    let layer = decoded_layer(&body, "region");
    assert_eq!(layer.features.len(), 1, "{:?}", layer.features);
    let TileGeometry::Polygons(polygons) = &layer.features[0].geometry else {
        panic!("not a polygon");
    };
    assert_eq!(polygons.len(), 1, "{polygons:?}");
    assert!(polygons[0].holes.is_empty(), "{polygons:?}");
    // the region covers the whole buffered tile
    let [min_x, min_y, max_x, max_y] = exterior_bounds(&layer.features[0].geometry);
    assert_near(min_x, -MVT_BUFFER, "west edge");
    assert_near(min_y, -MVT_BUFFER, "north edge");
    assert_near(max_x, MVT_EXTENT + MVT_BUFFER, "east edge");
    assert_near(max_y, MVT_EXTENT + MVT_BUFFER, "south edge");
}

#[tokio::test]
async fn array_and_object_properties_go_out_as_json_text_and_nulls_are_left_out() {
    let dir = tempfile::tempdir().unwrap();
    let region = serde_json::json!({
        "type": "Feature",
        "properties": {
            "name": "region",
            "count": 3,
            "tags": ["a", "b"],
            "owner": { "id": 7 },
            "note": null,
        },
        "geometry": {
            "type": "Polygon",
            "coordinates": [box_ring(7.2, 46.7, 7.4, 46.9)],
        },
    });
    let path = write_geojson(dir.path(), "region.geojson", region.to_string());
    let text = format!(
        r#"
[[layer]]
name = "region"
source = {{ kind = "geojson", path = "{path}" }}
"#
    );
    let app = app(&text);
    let (x, y) = tile_of(10, 7.3, 46.8);

    let (status, body) = get(&app, &format!("/tiles/region/10/{x}/{y}.mvt")).await;
    assert_eq!(status, StatusCode::OK);
    let layer = decoded_layer(&body, "region");
    assert_eq!(layer.features.len(), 1, "{:?}", layer.features);
    let attributes = &layer.features[0].attributes;
    let text_of = |key: &str| match attributes.get(key) {
        Some(AttributeValue::String(text)) => text.clone(),
        other => panic!("{key} is {other:?}"),
    };
    assert_eq!(text_of("name"), "region");
    assert_eq!(attributes.get("count"), Some(&AttributeValue::Integer(3)));
    assert_eq!(text_of("tags"), r#"["a","b"]"#);
    assert_eq!(text_of("owner"), r#"{"id":7}"#);
    assert!(!attributes.contains_key("note"), "{attributes:?}");
}

#[tokio::test]
async fn a_layer_serves_only_its_own_kind_of_tile_and_zonal_takes_rasters() {
    let dir = tempfile::tempdir().unwrap();
    let text = format!(
        "{}{}",
        cog_layer_file(dir.path()),
        vector_layer_file(dir.path())
    );
    let app = app(&text);
    let (x, y) = tile_of(12, 7.3, 46.83);

    let (status, body) = get(&app, &format!("/tiles/dem/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(opaque_pixels(&body) > 0);
    let refused = [
        (format!("/tiles/dem/12/{x}/{y}.mvt"), "raster"),
        (format!("/tiles/parcel-features/12/{x}/{y}"), "vector"),
        (format!("/tiles/parcel-features/12/{x}/{y}.png"), "vector"),
        (format!("/tiles/parcel-features/12/{x}/{y}.tif"), "vector"),
    ];
    for (uri, kind) in refused {
        let (status, body) = get(&app, &uri).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{uri}");
        let message = String::from_utf8(body).unwrap();
        assert!(message.contains(kind), "{uri}: {message}");
    }

    let window = serde_json::json!({
        "type": "FeatureCollection",
        "features": [],
        "bbox": [7.30, 46.81, 7.32, 46.83],
        "resolution": 100.0,
    });
    let mut series = window.clone();
    series["steps"] = serde_json::json!(["2024-06-01T00:00:00Z/2024-07-01T00:00:00Z"]);
    for (uri, body) in [
        ("/zonal/parcel-features", &window),
        ("/zonal/parcel-features/series", &series),
    ] {
        let response = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri(uri)
                    .header(axum::http::header::CONTENT_TYPE, "application/json")
                    .body(Body::from(serde_json::to_vec(body).unwrap()))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(response.status(), StatusCode::BAD_REQUEST, "{uri}");
        let message = axum::body::to_bytes(response.into_body(), 1 << 20)
            .await
            .unwrap();
        let message = String::from_utf8(message.to_vec()).unwrap();
        assert!(message.contains("vector"), "{uri}: {message}");
    }

    let (status, body) = get(&app, "/layers").await;
    assert_eq!(status, StatusCode::OK);
    let layers: serde_json::Value = serde_json::from_slice(&body).unwrap();
    let kinds: HashMap<&str, &str> = layers
        .as_array()
        .unwrap()
        .iter()
        .map(|l| (l["name"].as_str().unwrap(), l["kind"].as_str().unwrap()))
        .collect();
    assert_eq!(kinds["dem"], "raster");
    assert_eq!(kinds["parcel-features"], "vector");
    assert_eq!(kinds["shallow-features"], "vector");
    assert_eq!(layers[1]["source"], "geojson", "{layers}");
}

#[test]
fn a_vector_layer_takes_no_gray_and_a_burned_one_still_needs_one() {
    let dir = tempfile::tempdir().unwrap();
    let vector = vector_layer_file(dir.path());
    let config = Config::parse(&vector).expect("a vector layer needs no gray");
    Layer::build_all(config, 64 << 20, None, None).expect("a vector layer builds without gray");

    let with_gray = vector.replacen(
        "name = \"parcel-features\"",
        "name = \"parcel-features\"\ngray = { min = 0.0, max = 4.0 }",
        1,
    );
    let config = Config::parse(&with_gray).unwrap();
    let error = match Layer::build_all(config, 64 << 20, None, None) {
        Ok(_) => panic!("a vector layer took a gray range"),
        Err(error) => error,
    };
    assert!(error.contains("parcel-features"), "{error}");
    assert!(error.contains("gray"), "{error}");

    let burned = GEOJSON
        .replace("GEOJSON_PATH", "/parcels.geojson")
        .replace("gray = { min = 0.0, max = 4.0 }\n", "");
    let error = Config::parse(&burned).expect_err("burned values carry no range");
    assert!(error.contains("gray"), "{error}");
}

const HYDROLOGY: &str = r#"
[[layer]]
name = "directions"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 255.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "flow_direction"

[[layer]]
name = "accumulation"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 1000000.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "flow_accumulation"

[[layer]]
name = "basins"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 100.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "watershed"

[[layer]]
name = "streams"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 5.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "stream_order"
threshold = 100000.0
"#;

const HYDROLOGY_LON: (f64, f64) = (7.31, 7.36);
const HYDROLOGY_LAT: (f64, f64) = (46.75, 46.79);

fn hydrology_region() -> [f64; 4] {
    let to_utm = projicio_core::Transform::new("EPSG:4326", "EPSG:32632").unwrap();
    let mut region = [
        f64::INFINITY,
        f64::INFINITY,
        f64::NEG_INFINITY,
        f64::NEG_INFINITY,
    ];
    for lon in [HYDROLOGY_LON.0, HYDROLOGY_LON.1] {
        for lat in [HYDROLOGY_LAT.0, HYDROLOGY_LAT.1] {
            let projicio_core::Coord3d { x, y, .. } = to_utm
                .convert(projicio_core::Coord3d::new(lon, lat, 0.0))
                .unwrap();
            region = [
                region[0].min(x),
                region[1].min(y),
                region[2].max(x),
                region[3].max(y),
            ];
        }
    }
    region
}

fn hydrology_layer_file(cog_path: &str) -> String {
    let [min_x, min_y, max_x, max_y] = hydrology_region();
    HYDROLOGY.replace("COG_PATH", cog_path).replace(
        "REGION",
        &format!("[{min_x:?}, {min_y:?}, {max_x:?}, {max_y:?}]"),
    )
}

fn hydrology_tile() -> (u32, u32) {
    tile_of(
        12,
        (HYDROLOGY_LON.0 + HYDROLOGY_LON.1) / 2.0,
        (HYDROLOGY_LAT.0 + HYDROLOGY_LAT.1) / 2.0,
    )
}

async fn tile_band(app: &Router, uri: &str) -> Vec<f64> {
    let (status, body) = get(app, uri).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (bands, _) = read_tif(&body);
    bands.band(0).unwrap().data().to_vec()
}

#[test]
fn config_parses_the_hydrology_ops_and_each_needs_a_gray_range() {
    let text = hydrology_layer_file("/data/dem.tif");
    let config = Config::parse(&text).unwrap_or_else(|e| panic!("{e}"));
    let utm = geoplumb::Crs::from_epsg(32632).unwrap();
    for layer in &config.layers {
        let area = layer.work_area.as_ref().unwrap();
        assert_eq!((&area.crs.0, area.region), (&utm, hydrology_region()));
    }
    let ops: Vec<&OpConfig> = config.layers.iter().flat_map(|layer| &layer.ops).collect();
    assert!(
        matches!(
            ops[..],
            [
                OpConfig::FlowDirection { .. },
                OpConfig::FlowAccumulation { .. },
                OpConfig::Watershed { .. },
                OpConfig::StreamOrder {
                    threshold: 100000.0,
                    ..
                },
            ]
        ),
        "{ops:?}"
    );

    for gray in [
        "gray = { min = 0.0, max = 255.0 }\n",
        "gray = { min = 0.0, max = 1000000.0 }\n",
        "gray = { min = 0.0, max = 100.0 }\n",
        "gray = { min = 0.0, max = 5.0 }\n",
    ] {
        let error = Config::parse(&text.replacen(gray, "", 1))
            .expect_err("a hydrology layer took a gray range from its source");
        assert!(error.contains("gray"), "{error}");
    }

    let error = Config::parse(&text.replace("EPSG:32632", "32632"))
        .expect_err("a crs without its authority parsed");
    assert!(error.contains("EPSG:<code>"), "{error}");
}

#[test]
fn an_op_over_a_region_without_a_work_area_does_not_build() {
    let dir = tempfile::tempdir().unwrap();
    let storm = "rainfall_mm_per_hour = 60.0\ninfiltration_mm_per_hour = 12.0\nduration_minutes = 30.0\nroughness = 0.05";
    let starts = format!("starts = [{LEAST_COST_START:?}]");
    let path = format!("{starts}\ndestination = {LEAST_COST_DESTINATION:?}");
    for (op, settings) in [
        ("flow_direction", ""),
        ("flow_accumulation", ""),
        ("watershed", ""),
        ("stream_order", "threshold = 100000.0"),
        ("height_above_drainage", "threshold = 100000.0"),
        ("ls_factor", ""),
        ("wetness_index", ""),
        ("landslide_rain", ""),
        ("valley_flatness", ""),
        ("solar_energy", "date = \"2026-12-21\""),
        (
            "solar_energy_of_period",
            "first_date = \"2026-01-01\"\nlast_date = \"2026-12-31\"",
        ),
        (
            "horizon_report",
            "point = [7.5, 46.8]\ndate = \"2026-12-21\"",
        ),
        ("runoff", storm),
        ("cumulative_cost", &starts),
        ("walking_time", &starts),
        ("least_cost_path", &path),
    ] {
        let gray = match op {
            "least_cost_path" | "horizon_report" => "",
            _ => "gray = { min = 0.0, max = 1.0 }",
        };
        let text = format!(
            "[[layer]]\nname = \"whole\"\nsource = {{ kind = \"cog\", path = \"{}\" }}\n{gray}\n\
             [[layer.op]]\nkind = \"{op}\"\n{settings}\n",
            write_dem(dir.path())
        );
        let config = Config::parse(&text).unwrap_or_else(|e| panic!("{op}: {e}"));
        let error = Layer::build_all(config, 64 << 20, None, None)
            .err()
            .unwrap_or_else(|| panic!("{op} was built without a work_area"));
        assert!(error.contains(&format!("{op} computes")), "{error}");
        assert!(error.contains("needs a work_area"), "{error}");
    }
}

const SOLAR: &str = r#"
[[layer]]
name = "energy"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 10000.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "solar_energy"
date = "2026-12-21"

[[layer]]
name = "hours"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 24.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "solar_energy"
date = "2026-12-21"
output = "sun_hours"
"#;

#[tokio::test]
async fn a_solar_layer_serves_the_energy_and_the_sun_hours_of_its_date() {
    let dir = tempfile::tempdir().unwrap();
    let [min_x, min_y, max_x, max_y] = hydrology_region();
    let text = SOLAR.replace("COG_PATH", &write_dem(dir.path())).replace(
        "REGION",
        &format!("[{min_x:?}, {min_y:?}, {max_x:?}, {max_y:?}]"),
    );
    let served = app(&text);
    let (x, y) = hydrology_tile();
    // at 46.8 north on 21 december the day lasts 8.33 hours, and no slope gets more than 5000 watt hours
    for (layer, highest) in [("energy", 5000.0), ("hours", 8.5)] {
        let values = tile_band(&served, &format!("/tiles/{layer}/12/{x}/{y}.tif")).await;
        let finite: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
        assert!(!finite.is_empty() && finite.len() < values.len(), "{layer}");
        let most = finite.iter().copied().fold(0.0, f64::max);
        assert!(most > 0.25 * highest && most < highest, "{layer}: {most}");
    }

    let wrong_date = Config::parse(&text.replace("2026-12-21", "21/12/2026")).unwrap();
    let error = Layer::build_all(wrong_date, 64 << 20, None, None)
        .err()
        .expect("a date with slashes was accepted");
    assert!(error.to_string().contains("YYYY-MM-DD"), "{error}");
}

const TOPOGRAPHIC_CORRECTION: &str = r#"
[[layer]]
name = "heights"
source = { kind = "cog", path = "DEM_PATH" }

[[layer]]
name = "corrected"
source = { kind = "cog", path = "IMAGE_PATH" }
gray = { min = 0.0, max = 300.0 }

[[layer.op]]
kind = "topographic_correction"
dem = "heights"
sun_zenith = 50.0
sun_azimuth = 180.0
crs = "EPSG:32632"
region = [350000.0, 5170000.0, 370000.0, 5195000.0]
resolution = 100.0
"#;

fn write_rows(dir: &Path, name: &str, tile_side: u32, value_of_row: fn(usize) -> f64) -> String {
    write_cells(dir, name, tile_side, |row, _| value_of_row(row))
}

fn write_cells(
    dir: &Path,
    name: &str,
    tile_side: u32,
    value_at: impl Fn(usize, usize) -> f64,
) -> String {
    let values = (0..W * H)
        .map(|index| value_at(index / W, index % W))
        .collect();
    let raster = Raster::from_vec(W, H, values, CELL, f64::NAN).unwrap();
    let path = dir.join(name);
    let params = CogParams {
        tile_width: tile_side,
        tile_height: tile_side,
        ..cog_params()
    };
    write_cog(&raster, &params, &mut std::fs::File::create(&path).unwrap()).unwrap();
    path.display().to_string().replace('\\', "/")
}

// rows are 111.2 m, so the ground rises southward at 10 degrees, is level and falls southward at 20 degrees
fn write_slopes(dir: &Path) -> String {
    write_rows(dir, "dem.tif", 512, |row| {
        9000.0 + 19.6 * row.min(130) as f64 - 40.5 * row.max(270) as f64
    })
}

// 50 and 200 times the cosine of the 60, 50 and 30 degrees between the slopes and a sun 40 degrees high in the south
fn brightness(row: usize) -> f64 {
    match row {
        ..129 => 150.0,
        132..269 => 178.6,
        272.. => 223.2,
        _ => f64::NAN,
    }
}

#[tokio::test]
async fn a_topographic_correction_layer_serves_one_value_for_every_slope() {
    let dir = tempfile::tempdir().unwrap();
    let text = TOPOGRAPHIC_CORRECTION
        .replace("DEM_PATH", &write_slopes(dir.path()))
        .replace(
            "IMAGE_PATH",
            &write_rows(dir.path(), "image.tif", 256, brightness),
        );
    let served = app(&text);
    let (x, y) = tile_of(10, 7.2, 46.8);
    let values = tile_band(&served, &format!("/tiles/corrected/10/{x}/{y}.tif")).await;
    let finite: Vec<f64> = values.into_iter().filter(|v| v.is_finite()).collect();
    assert!(finite.len() > 10_000, "{}", finite.len());
    for value in finite {
        assert!((value - 178.6).abs() < 0.5, "{value}");
    }

    let no_dem = Config::parse(&text.replace("dem = \"heights\"", "dem = \"other\"")).unwrap_err();
    assert!(no_dem.contains("dem layer other"), "{no_dem}");
    for (angles, expected) in [
        ("", "only a stac source"),
        ("sun_azimuth = 180.0\n", "together"),
    ] {
        let given = "sun_zenith = 50.0\nsun_azimuth = 180.0\n";
        let error = Config::parse(&text.replace(given, angles)).unwrap_err();
        assert!(error.contains(expected), "{error}");
    }
    let below_horizon = Config::parse(&text.replace("50.0", "95.0")).unwrap();
    let error = Layer::build_all(below_horizon, 64 << 20, None, None)
        .err()
        .expect("a sun below the horizon was accepted");
    assert!(error.contains("zenith angle"), "{error}");
}

#[tokio::test]
async fn a_topographic_correction_layer_takes_its_classes_from_another_layer() {
    // the second cover is lit twice as brightly by direct light and as brightly by the sky
    fn class_at(column: usize) -> f64 {
        if column < 150 { 1.0 } else { 2.0 }
    }
    let dir = tempfile::tempdir().unwrap();
    let image = write_cells(dir.path(), "image.tif", 256, |row, column| {
        let first_cover = brightness(row);
        class_at(column) * (first_cover - 50.0) + 50.0
    });
    let classes = write_cells(dir.path(), "classes.tif", 512, |_, column| class_at(column));
    let text = TOPOGRAPHIC_CORRECTION
        .replace("DEM_PATH", &write_slopes(dir.path()))
        .replace("IMAGE_PATH", &image)
        .replace(
            "dem = \"heights\"",
            "dem = \"heights\"\nclasses = \"cover\"",
        );
    let class_layer = format!(
        "[[layer]]\nname = \"cover\"\nsource = {{ kind = \"cog\", path = \"{classes}\", value_kind = \"categorical\" }}\n"
    );
    let served = app(&format!("{class_layer}{text}"));
    let (x, y) = tile_of(10, 7.2, 46.8);
    let values = tile_band(&served, &format!("/tiles/corrected/10/{x}/{y}.tif")).await;
    let near = |expected: f64| {
        let same = values.iter().filter(|v| (*v - expected).abs() < 0.5);
        same.count()
    };
    let finite = values.iter().filter(|v| v.is_finite()).count();
    let (first, second) = (near(178.6), near(307.2));
    assert!(first > 5000 && second > 5000, "{first} {second}");
    // web mercator pixels over the border of the covers have values of both
    assert!(
        first + second > finite * 98 / 100,
        "{first} {second} {finite}"
    );

    let missing = Config::parse(&text).unwrap_err();
    assert!(missing.contains("class layer cover"), "{missing}");
    let itself = text.replace("classes = \"cover\"", "classes = \"corrected\"");
    let itself = Config::parse(&itself).unwrap_err();
    assert!(itself.contains("without either"), "{itself}");
    let continuous = class_layer.replace(", value_kind = \"categorical\"", "");
    let continuous = Config::parse(&format!("{continuous}{text}")).unwrap();
    let error = Layer::build_all(continuous, 64 << 20, None, None)
        .err()
        .expect("a continuous raster was accepted as classes");
    assert!(error.contains("categorical"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_tile_with_a_time_is_corrected_with_an_older_dem_and_older_classes() {
    let dir = tempfile::tempdir().unwrap();
    let image = write_rows(dir.path(), "image.tif", 256, brightness);
    let classes = write_rows(dir.path(), "classes.tif", 512, |_| 1.0);
    let mut hosted = Vec::new();
    for path in [write_slopes(dir.path()), classes] {
        let file = hosted_dem(std::fs::read(path).unwrap(), "\"file\"");
        let file = std::sync::Arc::new(std::sync::RwLock::new(file));
        hosted.push(hosted_file::host(file).await);
    }
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let search = move |axum::extract::RawQuery(query): axum::extract::RawQuery| {
        let query = query.unwrap();
        let file = &hosted[usize::from(query.contains("collections=cover"))];
        let item = serde_json::json!({
            "id": "of-2021",
            "bbox": [7.0, 46.6, 7.6, 47.0],
            "properties": { "datetime": "2021-01-01T00:00:00Z", "proj:epsg": 4326 },
            "assets": { "data": { "href": file } }
        });
        let items = if query.contains("2021") {
            vec![item]
        } else {
            vec![]
        };
        std::future::ready(serde_json::json!({ "features": items }).to_string())
    };
    let search = Router::new().route("/search", axum::routing::get(search));
    tokio::spawn(async move { axum::serve(listener, search).await.unwrap() });
    let stac = |collection: &str, value_kind: &str| {
        format!(
            "{{ kind = \"stac\", api = \"{api}\", collection = \"{collection}\", assets = [\"data\"], \
             bbox = [7.0, 46.6, 7.6, 47.0], datetime = \"2021-01-01T00:00:00Z\", value_kind = \"{value_kind}\" }}"
        )
    };
    let corrected = TOPOGRAPHIC_CORRECTION
        .replace(
            "{ kind = \"cog\", path = \"DEM_PATH\" }",
            &stac("heights", "continuous"),
        )
        .replace("IMAGE_PATH", &image)
        .replace(
            "dem = \"heights\"",
            "dem = \"heights\"\nclasses = \"cover\"",
        );
    let text = format!(
        "[[layer]]\nname = \"cover\"\nsource = {}\n{corrected}",
        stac("cover", "categorical")
    );
    let served = tokio::task::spawn_blocking(move || app(&text))
        .await
        .unwrap();
    let (x, y) = tile_of(10, 7.2, 46.8);
    let tile = format!("/tiles/corrected/10/{x}/{y}.tif");
    let with_values = |values: Vec<f64>| values.iter().filter(|v| v.is_finite()).count();
    let without_time = with_values(tile_band(&served, &tile).await);
    assert!(without_time > 10_000, "{without_time}");
    let day = "2026-09-13T00:00:00Z/2026-09-14T00:00:00Z";
    let on_a_day = with_values(tile_band(&served, &format!("{tile}?t={day}")).await);
    assert_eq!(on_a_day, without_time);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_topographic_correction_layer_takes_the_sun_from_its_scene() {
    let dir = tempfile::tempdir().unwrap();
    let dem = write_slopes(dir.path());
    let image = write_rows(dir.path(), "image.tif", 256, brightness);
    let image = std::fs::read(image).unwrap();
    let hosted = std::sync::Arc::new(std::sync::RwLock::new(hosted_dem(image, "\"image\"")));
    let scene = hosted_file::host(hosted).await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let api = format!("http://{}", listener.local_addr().unwrap());
    let search = move |axum::extract::RawQuery(query): axum::extract::RawQuery| {
        let next_day = query.unwrap().contains("2024-06-16");
        let (day, elevation) = if next_day { (16, 39.0) } else { (15, 40.0) };
        std::future::ready(
            serde_json::json!({ "features": [{
                "id": "scene",
                "bbox": [7.0, 46.6, 7.6, 47.0],
                "properties": {
                    "datetime": format!("2024-06-{day}T10:00:00Z"),
                    "proj:epsg": 4326,
                    "view:sun_elevation": elevation,
                    "view:sun_azimuth": 180.0,
                },
                "assets": { "data": { "href": format!("{scene}?day={day}") } }
            }] })
            .to_string(),
        )
    };
    let search = Router::new().route("/search", axum::routing::get(search));
    tokio::spawn(async move { axum::serve(listener, search).await.unwrap() });
    let text = TOPOGRAPHIC_CORRECTION
        .replace("DEM_PATH", &dem)
        .replace(
            "{ kind = \"cog\", path = \"IMAGE_PATH\" }",
            &format!(
                "{{ kind = \"stac\", api = \"{api}\", collection = \"c\", assets = [\"data\"], \
                 bbox = [7.0, 46.6, 7.6, 47.0], datetime = \"2024-06-15T10:00:00Z\" }}"
            ),
        )
        .replace("sun_zenith = 50.0\nsun_azimuth = 180.0\n", "");
    let served = tokio::task::spawn_blocking(move || app(&text))
        .await
        .unwrap();
    let (x, y) = tile_of(10, 7.2, 46.8);
    let tile = format!("/tiles/corrected/10/{x}/{y}.tif");
    let values = tile_band(&served, &tile).await;
    let finite: Vec<f64> = values.into_iter().filter(|v| v.is_finite()).collect();
    assert!(finite.len() > 10_000, "{}", finite.len());
    for value in finite {
        assert!((value - 178.6).abs() < 0.5, "{value}");
    }

    let next_day = "2024-06-16T00:00:00Z/2024-06-17T00:00:00Z";
    let (status, body) = get(&served, &format!("{tile}?t={next_day}")).await;
    let message = String::from_utf8(body).unwrap();
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains("sun's angles from its scene"), "{message}");
}

#[tokio::test]
async fn every_hydrology_op_serves_a_tile_cut_from_its_region() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&hydrology_layer_file(&write_dem(dir.path())));
    let (x, y) = hydrology_tile();
    let finite = |values: &[f64]| -> Vec<f64> {
        let finite: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
        assert!(!finite.is_empty(), "the tile holds no region cell");
        assert!(
            finite.len() < values.len(),
            "the tile holds no cell outside the region"
        );
        finite
    };

    let directions = tile_band(&app, &format!("/tiles/directions/12/{x}/{y}.tif")).await;
    let codes = [0.0, 1.0, 2.0, 4.0, 8.0, 16.0, 32.0, 64.0, 128.0];
    let directions = finite(&directions);
    assert!(
        directions.iter().all(|code| codes.contains(code)),
        "{directions:?}"
    );
    assert!(
        directions.iter().any(|code| *code != 0.0),
        "every cell is a pit"
    );

    let accumulation = tile_band(&app, &format!("/tiles/accumulation/12/{x}/{y}.tif")).await;
    let accumulation = finite(&accumulation);
    let smallest = accumulation.iter().copied().fold(f64::INFINITY, f64::min);
    let largest = accumulation.iter().copied().fold(0.0, f64::max);
    assert!(smallest > 0.0, "{smallest}");
    assert!(
        largest > 10.0 * smallest,
        "no cell gathers the flow of many: {smallest} to {largest}"
    );

    let basins = tile_band(&app, &format!("/tiles/basins/12/{x}/{y}.tif")).await;
    let basins = finite(&basins);
    assert!(
        basins
            .iter()
            .all(|label| *label >= 1.0 && label.fract() == 0.0),
        "{basins:?}"
    );

    let (status, body) = get(&app, &format!("/tiles/streams/12/{x}/{y}.tif")).await;
    assert_eq!(status, StatusCode::OK);
    let (bands, _) = read_tif(&body);
    let orders: Vec<f64> = bands
        .band(0)
        .unwrap()
        .data()
        .iter()
        .copied()
        .filter(|v| v.is_finite())
        .collect();
    assert!(!orders.is_empty(), "no cell gathers 100000 square metres");
    assert!(
        orders
            .iter()
            .all(|order| *order >= 1.0 && order.fract() == 0.0),
        "{orders:?}"
    );

    let (status, png) = get(&app, &format!("/tiles/directions/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    assert!(opaque_pixels(&png) > 0);
}

const WALLED_VALLEY_SIDE: usize = 21;
const WALLED_VALLEY_CELL: f64 = 30.0;
const WALLED_VALLEY_REGION: [f64; 4] = [380000.0, 5169370.0, 380630.0, 5170000.0];

fn write_walled_valley(dir: &Path) -> String {
    // valleys falling south along columns 10 and 20 have a wall across row 10, higher than the ridge between them
    let elevations = (0..WALLED_VALLEY_SIDE * WALLED_VALLEY_SIDE)
        .map(|index| {
            let (row, column) = (index / WALLED_VALLEY_SIDE, index % WALLED_VALLEY_SIDE);
            let ridge = column.abs_diff(10).min(column.abs_diff(20)) as f64;
            let ground = 100.0 - row as f64 + ridge;
            if row == 10 { ground.max(99.0) } else { ground }
        })
        .collect();
    write_walled_valley_grid(&dir.join("walled-valley.tif"), elevations)
}

fn write_walled_valley_grid(path: &Path, values: Vec<f64>) -> String {
    let grid = Raster::from_vec(
        WALLED_VALLEY_SIDE,
        WALLED_VALLEY_SIDE,
        values,
        WALLED_VALLEY_CELL,
        f64::NAN,
    )
    .unwrap();
    let params = CogParams {
        overview_levels: 0,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: WALLED_VALLEY_REGION[0],
        origin_y: WALLED_VALLEY_REGION[3],
        pixel_width: WALLED_VALLEY_CELL,
        pixel_height: WALLED_VALLEY_CELL,
        ..cog_params()
    };
    write_cog(&grid, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
    path.display().to_string().replace('\\', "/")
}

fn walled_valley_layer(dem: &str, name: &str, op: &str, settings: &str) -> String {
    format!(
        r#"
[[layer]]
name = "{name}"
source = {{ kind = "cog", path = "{dem}" }}
gray = {{ min = 0.0, max = 1000000.0 }}
work_area = {{ crs = "EPSG:32632", region = {WALLED_VALLEY_REGION:?}, resolution = {WALLED_VALLEY_CELL:?} }}

[[layer.op]]
kind = "{op}"
{settings}
"#
    )
}

fn walled_valley_app(text: &str, export_dir: &Path) -> Router {
    let config = Config::parse(text).unwrap_or_else(|e| panic!("{e}"));
    let layers = Layer::build_all(config, 64 << 20, None, None).expect("the layers must build");
    router(layers, Some(export_dir.to_path_buf()))
}

async fn walled_valley_export(app: &Router, name: &str) -> Vec<f64> {
    let [min_x, min_y, max_x, max_y] = WALLED_VALLEY_REGION;
    let bbox = format!("{min_x},{min_y},{max_x},{max_y}");
    let path = format!("/export/{name}?bbox={bbox}&crs=EPSG:32632&resolution=30");
    let (status, body) = get(app, &path).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (bands, _) = read_tif(&body);
    bands.band(0).unwrap().data().to_vec()
}

#[tokio::test]
async fn a_layer_file_picks_filled_depressions_and_multiple_flow() {
    let dir = tempfile::tempdir().unwrap();
    let dem = write_walled_valley(dir.path());
    let layer =
        |name: &str, settings: &str| walled_valley_layer(&dem, name, "flow_accumulation", settings);
    let text = [
        layer("filled", "depressions = \"fill\""),
        layer("breached", "depressions = \"breach\""),
        layer("multiple", "partition = \"multiple\""),
    ]
    .concat();
    let app = walled_valley_app(&text, dir.path());
    let crossing = 10 * WALLED_VALLEY_SIDE + 10;
    let cell_area = WALLED_VALLEY_CELL * WALLED_VALLEY_CELL;
    let area_above_the_wall = (10 * WALLED_VALLEY_SIDE) as f64 * cell_area;

    let filled = walled_valley_export(&app, "filled").await;
    assert!(filled[crossing] < 0.1 * area_above_the_wall, "{filled:?}");
    let breached = walled_valley_export(&app, "breached").await;
    assert!(
        breached[crossing] > 0.5 * area_above_the_wall,
        "{breached:?}"
    );
    let multiple = walled_valley_export(&app, "multiple").await;
    assert!(
        multiple[crossing] > 0.5 * area_above_the_wall,
        "{multiple:?}"
    );
    let is_whole_cells = |area: &f64| (area / cell_area).fract() == 0.0;
    assert!(breached.iter().all(is_whole_cells));
    assert!(!multiple.iter().all(is_whole_cells));

    let error = Config::parse(&layer("carved", "depressions = \"carve\""))
        .expect_err("an unknown depression setting parsed");
    assert!(error.contains("breach"), "{error}");
}

#[tokio::test]
async fn hydrology_ops_breach_depressions_unless_the_layer_file_names_fill() {
    let dir = tempfile::tempdir().unwrap();
    let dem = write_walled_valley(dir.path());
    let ops = [
        ("flow_direction", ""),
        ("flow_accumulation", ""),
        ("watershed", ""),
        ("stream_order", "threshold = 90000.0"),
    ];
    let mut text = String::new();
    for (op, threshold) in ops {
        for (name, depressions) in [
            ("default", ""),
            ("breach", "depressions = \"breach\""),
            ("fill", "depressions = \"fill\""),
        ] {
            let settings = format!("{depressions}\n{threshold}");
            text += &walled_valley_layer(&dem, &format!("{op}-{name}"), op, &settings);
        }
    }
    let app = walled_valley_app(&text, dir.path());
    for (op, _) in ops {
        // nodata cells are NaN, which equals nothing
        let export = async |name: &str| -> Vec<u64> {
            let cells = walled_valley_export(&app, &format!("{op}-{name}")).await;
            cells.iter().map(|value| value.to_bits()).collect()
        };
        let default = export("default").await;
        assert_eq!(default, export("breach").await, "{op}");
        assert_ne!(default, export("fill").await, "{op}");
    }
}

const SOIL_LOSS: &str = r#"
[[layer]]
name = "ls"
source = { kind = "cog", path = "DEM_PATH" }
gray = { min = 0.0, max = 20.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 30.0 }

[[layer.op]]
kind = "ls_factor"
longest_slope_metres = 304.8

[[layer]]
name = "soil-loss"
fanin = { kind = "combine", op = "multiply" }
gray = { min = 0.0, max = 50.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 30.0 }

[[layer.input]]
source = { kind = "cog", path = "DEM_PATH" }

[[layer.input.op]]
kind = "ls_factor"
longest_slope_metres = 304.8

[[layer.input]]
source = { kind = "cog", path = "ERODIBILITY_PATH" }

[[layer.input]]
source = { kind = "cog", path = "LAND_COVER_PATH", value_kind = "categorical" }

[[layer.input.op]]
kind = "reclassify"
classes = [
    { min = 10.0, max = 11.0, value = 0.003 },
    { min = 40.0, max = 41.0, value = 0.25 },
]

[[layer.op]]
kind = "unary"
op = { multiply = 850.0 }
"#;

#[tokio::test]
async fn soil_loss_is_the_product_of_the_ls_factor_and_the_other_factors() {
    let dir = tempfile::tempdir().unwrap();
    let write = |name: &str, value: fn(usize, usize) -> f64| {
        let side = WALLED_VALLEY_SIDE;
        let cells = (0..side * side).map(|index| value(index / side, index % side));
        write_walled_valley_grid(&dir.path().join(name), cells.collect())
    };
    let erodibility = |_, column| if column < 10 { 0.03 } else { 0.04 };
    let land_cover = |row, _| if row < 8 { 10.0 } else { 40.0 };
    let text = SOIL_LOSS
        .replace(
            "DEM_PATH",
            &write("plane.tif", |row, _| 500.0 - 3.0 * row as f64),
        )
        .replace("ERODIBILITY_PATH", &write("erodibility.tif", erodibility))
        .replace("LAND_COVER_PATH", &write("cover.tif", land_cover))
        .replace("REGION", &format!("{WALLED_VALLEY_REGION:?}"));
    let app = walled_valley_app(&text, dir.path());
    let ls = walled_valley_export(&app, "ls").await;
    let soil_loss = walled_valley_export(&app, "soil-loss").await;

    // the stretch of 30 m that ends at the longest slope, 121.92 m when the layer file names none
    for (setting, expected) in [("longest_slope_metres = 100.0", 3.5661), ("", 4.0181)] {
        let other = text.replace("longest_slope_metres = 304.8", setting);
        let factors = walled_valley_export(&walled_valley_app(&other, dir.path()), "ls").await;
        let factor = factors[5 * WALLED_VALLEY_SIDE + 10];
        assert!((factor - expected).abs() < 1e-3, "{setting}: {factor}");
    }

    // a 10 percent slope 150 to 180 m from its top, then one the longest slope ends at 304.8 m
    let at = |row: usize| ls[row * WALLED_VALLEY_SIDE + 10];
    assert!((at(5) - 5.0329).abs() < 1e-3, "{}", at(5));
    assert!((at(10) - 6.7393).abs() < 1e-3, "{}", at(10));
    for (index, (&factor, &loss)) in ls.iter().zip(&soil_loss).enumerate() {
        let (row, column) = (index / WALLED_VALLEY_SIDE, index % WALLED_VALLEY_SIDE);
        let last = WALLED_VALLEY_SIDE - 1;
        if row == 0 || column == 0 || row == last || column == last {
            assert!(factor.is_nan() && loss.is_nan(), "({row},{column})");
            continue;
        }
        let cover = if row < 8 { 0.003 } else { 0.25 };
        let expected = 850.0 * factor * erodibility(row, column) * cover;
        assert!(
            (loss - expected).abs() < 1e-9 * expected,
            "({row},{column}): {loss} is not {expected}"
        );
    }
}

#[tokio::test]
async fn combine_subtracts_every_later_input_from_the_first() {
    let dir = tempfile::tempdir().unwrap();
    let mut text = String::from(
        r#"
[[layer]]
name = "left"
fanin = { kind = "combine", op = "subtract" }
gray = { min = 0.0, max = 100.0 }
"#,
    );
    for value in [100.0, 7.0, 20.0] {
        let cells = vec![value; WALLED_VALLEY_SIDE * WALLED_VALLEY_SIDE];
        let path = write_walled_valley_grid(&dir.path().join(format!("{value}.tif")), cells);
        text += &format!("\n[[layer.input]]\nsource = {{ kind = \"cog\", path = \"{path}\" }}\n");
    }
    let app = walled_valley_app(&text, dir.path());
    let left = walled_valley_export(&app, "left").await;
    assert!(left.iter().all(|value| *value == 73.0), "{left:?}");
}

#[tokio::test]
async fn a_region_over_the_pixel_cap_answers_400_on_tiles_and_exports() {
    let dir = tempfile::tempdir().unwrap();
    let config = Config::parse(&hydrology_layer_file(&write_dem(dir.path()))).unwrap();
    // about 3000 region cells at level 0 against a cap of a few hundred
    let layers = Layer::build_all(config, 16 << 10, None, None).expect("the layers must build");
    let app = router(layers, Some(dir.path().to_path_buf()));

    let (x, y) = hydrology_tile();
    let (status, body) = get(&app, &format!("/tiles/accumulation/12/{x}/{y}.png")).await;
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains("pixel cap"), "{message}");

    let [min_x, min_y, max_x, max_y] = hydrology_region();
    let (status, body) = get(
        &app,
        &format!(
            "/export/accumulation?bbox={min_x},{min_y},{max_x},{max_y}&crs=EPSG:32632&resolution=30"
        ),
    )
    .await;
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains("pixel cap"), "{message}");
}

const FLOOD: &str = r#"
[[layer]]
name = "flood"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 40.0 }

[[layer.op]]
kind = "flood_depth"
water_level = 340.0
starting_points = [[7.3, 46.8]]

[[layer]]
name = "above-drainage"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 100.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "height_above_drainage"
threshold = 100000.0
"#;

#[tokio::test]
async fn flood_layers_serve_depths_and_heights_and_name_a_dry_point() {
    let dir = tempfile::tempdir().unwrap();
    let text = FLOOD
        .replace("COG_PATH", &write_dem(dir.path()))
        .replace("REGION", &format!("{:?}", hydrology_region()));
    let served = app(&text);
    let (x, y) = tile_of(12, 7.3, 46.8);
    let depths = tile_band(&served, &format!("/tiles/flood/12/{x}/{y}.tif")).await;
    let wet: Vec<f64> = depths.iter().copied().filter(|d| d.is_finite()).collect();
    assert!(!wet.is_empty() && wet.len() < depths.len());
    // the lowest ground of the dem is at 300
    assert!(wet.iter().all(|d| *d > 0.0 && *d <= 40.0), "{wet:?}");
    assert!(wet.iter().any(|d| *d > 5.0), "{wet:?}");

    let (x, y) = hydrology_tile();
    let heights = tile_band(&served, &format!("/tiles/above-drainage/12/{x}/{y}.tif")).await;
    let heights: Vec<f64> = heights.into_iter().filter(|h| h.is_finite()).collect();
    assert!(heights.iter().any(|h| h.abs() < 0.5), "{heights:?}");
    assert!(heights.iter().any(|h| *h > 5.0), "{heights:?}");

    let (x, y) = tile_of(12, 7.3, 46.8);
    let dry = app(&text.replace("340.0", "330.0"));
    let (status, body) = get(&dry, &format!("/tiles/flood/12/{x}/{y}.tif")).await;
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(
        message.contains("starting point 7.3") && message.contains("is on ground at 33"),
        "{message}"
    );

    for gray in [
        "gray = { min = 0.0, max = 40.0 }\n",
        "gray = { min = 0.0, max = 100.0 }\n",
    ] {
        let error = Config::parse(&text.replace(gray, "")).expect_err(gray);
        assert!(error.contains("gray"), "{error}");
    }
}

#[tokio::test]
async fn a_horizon_at_the_edge_of_the_region_answers_400_with_the_reason() {
    let dir = tempfile::tempdir().unwrap();
    let region = hydrology_region();
    let to_degrees = projicio_core::Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let edge = projicio_core::Coord3d::new(region[0] + 10.0, (region[1] + region[3]) / 2.0, 0.0);
    let edge = to_degrees.convert(edge).unwrap();
    let text = format!(
        r#"
[[layer]]
name = "horizon"
source = {{ kind = "cog", path = "{}" }}
work_area = {{ crs = "EPSG:32632", region = {region:?}, resolution = 50.0 }}

[[layer.op]]
kind = "horizon_report"
point = [{:?}, {:?}]
date = "2026-12-21"
"#,
        write_dem(dir.path()),
        edge.x,
        edge.y
    );
    let (x, y) = hydrology_tile();
    let (status, body) = get(&app(&text), &format!("/tiles/horizon/12/{x}/{y}.mvt")).await;
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains("has no height"), "{message}");
}

const RUNOFF: &str = r#"
[[layer]]
name = "puddles"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 0.03 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 50.0 }

[[layer.op]]
kind = "runoff"
rainfall_mm_per_hour = 60.0
infiltration_mm_per_hour = 12.0
duration_minutes = 30.0
roughness = 0.05
"#;

fn runoff_layer(dir: &Path, ground_at_column: impl Fn(usize) -> f64) -> String {
    let path = dir.join("ground.tif");
    let ground = (0..W * H)
        .map(|index| ground_at_column(index % W))
        .collect();
    let ground = Raster::from_vec(W, H, ground, CELL, f64::NAN).unwrap();
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog(&ground, &cog_params(), &mut file).unwrap();
    RUNOFF
        .replace("COG_PATH", &path.display().to_string().replace('\\', "/"))
        .replace("REGION", &format!("{:?}", hydrology_region()))
}

async fn sorted_depths_and_discharges(app: &Router) -> [Vec<f64>; 2] {
    let (x, y) = hydrology_tile();
    let (status, body) = get(app, &format!("/tiles/puddles/12/{x}/{y}.tif")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let (bands, _) = read_tif(&body);
    [0, 1].map(|band| {
        let cells = bands.band(band).unwrap().data().iter().copied();
        let mut finite: Vec<f64> = cells.filter(|v| v.is_finite()).collect();
        finite.sort_by(f64::total_cmp);
        finite
    })
}

#[tokio::test]
async fn half_the_roughness_doubles_the_discharge_of_a_runoff_layer() {
    let dir = tempfile::tempdir().unwrap();
    let smooth = runoff_layer(dir.path(), |column| 900.0 - 2.0 * column as f64);
    let rough = smooth.replace("roughness = 0.05", "roughness = 0.1");
    let mut medians = Vec::new();
    for text in [smooth, rough] {
        let [_, discharges] = sorted_depths_and_discharges(&app(&text)).await;
        medians.push(discharges[discharges.len() / 2]);
    }
    // most cells still have the depth of the rain, which roughness does not change
    assert!((medians[0] / medians[1] - 2.0).abs() < 0.01, "{medians:?}");
}

#[tokio::test]
async fn a_runoff_layer_gives_the_flow_per_metre_of_width_on_a_slope_to_the_southeast() {
    let dir = tempfile::tempdir().unwrap();
    let slope = (0..WALLED_VALLEY_SIDE * WALLED_VALLEY_SIDE)
        .map(|index| 500.0 - 2.0 * (index / WALLED_VALLEY_SIDE + index % WALLED_VALLEY_SIDE) as f64)
        .collect();
    let dem = write_walled_valley_grid(&dir.path().join("slope.tif"), slope);
    let settings = r#"
rainfall_mm_per_hour = 60.0
infiltration_mm_per_hour = 24.0
duration_minutes = 120.0
roughness = 0.05

[[layer.op]]
kind = "bandmath"
expr = "b2"
min = 0.0
max = 1.0
"#;
    let layer = walled_valley_layer(&dem, "flow", "runoff", settings);
    let app = walled_valley_app(&layer, dir.path());
    let per_metre = walled_valley_export(&app, "flow").await;
    for (row, column) in [(10, 4), (6, 12), (18, 12)] {
        // the flow line comes from the nearer of the north and the west side
        let distance = (row.min(column) as f64 + 0.5) * WALLED_VALLEY_CELL * 2_f64.sqrt();
        let expected = 36.0 / 1000.0 / 3600.0 * distance;
        let got = per_metre[row * WALLED_VALLEY_SIDE + column];
        assert!(
            (got / expected - 1.0).abs() < 0.03,
            "row {row}, column {column}: {got} is not {expected}"
        );
    }
}

#[tokio::test]
async fn a_runoff_tile_that_takes_too_long_answers_400_with_the_longest_storm_that_fits() {
    let dir = tempfile::tempdir().unwrap();
    let days = runoff_layer(dir.path(), |column| 900.0 - 2.0 * column as f64)
        .replace("duration_minutes = 30.0", "duration_minutes = 1000000.0");
    let depth_contours = days.replace("gray = { min = 0.0, max = 0.03 }\n", "")
        + r#"
[[layer.op]]
kind = "bandmath"
expr = "b0"
min = 0.0
max = 1.0

[[layer.op]]
kind = "contours"
interval = 0.1
"#;
    let (x, y) = hydrology_tile();
    for (text, format) in [(days, "png"), (depth_contours, "mvt")] {
        let uri = format!("/tiles/puddles/12/{x}/{y}.{format}");
        let (status, body) = get(&app(&text), &uri).await;
        let message = String::from_utf8_lossy(&body);
        assert_eq!(status, StatusCode::BAD_REQUEST, "{format}: {message}");
        assert!(
            message.contains("duration_minutes = 1000000 ")
                && message.contains("the longest storm that fits is"),
            "{message}"
        );
    }
}

#[tokio::test]
async fn a_runoff_layer_on_level_ground_serves_the_rain_that_did_not_infiltrate() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&runoff_layer(dir.path(), |_| 430.0));

    let (x, y) = hydrology_tile();
    let [depths, discharges] = sorted_depths_and_discharges(&app).await;
    // 48 mm an hour for half an hour, and water drains only near the region's border
    let expected = 0.024;
    assert!((depths[depths.len() / 2] - expected).abs() < 1e-6);
    assert!(depths.last().unwrap() - expected < 1e-6);
    assert!(depths[0] < 0.9 * expected, "nothing drains at the border");
    assert!(discharges[discharges.len() / 2] < 1e-3);

    let (status, png) = get(&app, &format!("/tiles/puddles/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let brightest = opaque_grays(&png).into_iter().max().unwrap();
    // the png shows the depth, 0.024 of 0.03
    assert!((203..=205).contains(&brightest), "{brightest}");
}

const CAST_STRIPES: [f64; 6] = [-5.0, 2.5, 300.0, 100.0, f64::NAN, 7.4];

fn write_cast_stripes(dir: &Path) -> String {
    let data = (0..W * H)
        .map(|index| CAST_STRIPES[(index % W) / (W / CAST_STRIPES.len())])
        .collect();
    let raster = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    let params = CogParams {
        // terrano averages the overviews it writes
        overview_levels: 0,
        ..cog_params()
    };
    let path = dir.join("stripes.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog(&raster, &params, &mut file).unwrap();
    path.display().to_string().replace('\\', "/")
}

const CAST_LAYER: &str = r#"
[[layer]]
name = "narrowed"
source = { kind = "cog", path = "STRIPES_PATH", value_kind = "categorical" }
gray = { min = 0.0, max = 255.0 }

[[layer.op]]
kind = "cast"
dtype = "u8"
NODATA
"#;

#[tokio::test]
async fn a_cast_op_narrows_rounds_and_saturates_into_its_dtype() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_cast_stripes(dir.path());
    let app = app(&CAST_LAYER
        .replace("STRIPES_PATH", &path)
        .replace("NODATA", "nodata = 0"));
    let (x, y) = tile_of(9, 7.3, 46.8);
    let (status, tif) = get(&app, &format!("/tiles/narrowed/9/{x}/{y}.tif")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&tif));

    let reader = CogReader::open(tif.as_slice()).unwrap();
    let base = &reader.levels()[0];
    assert_eq!(base.sample_format(), terrano_core::SampleFormat::U8);
    assert_eq!(base.nodata(), Some(0.0.into()));
    let read = reader
        .read_window_typed(0, 0, 0, base.width, base.height)
        .unwrap();
    let terrano_core::TypedBand::U8 { samples, nodata } = &read[0] else {
        panic!("the cast tile is not u8");
    };
    assert_eq!(*nodata, Some(0));
    let codes: std::collections::BTreeSet<u8> = samples.values().iter().copied().collect();
    // -5 saturates onto the sentinel 0 and steps up to 1, 2.5 rounds away from zero, 300 saturates
    let narrowed: std::collections::BTreeSet<u8> = [0, 1, 3, 7, 100, 255].into();
    assert_eq!(codes, narrowed);
}

#[test]
fn a_cast_op_refuses_a_dtype_it_cannot_build() {
    let cases = [
        ("dtype = \"u9\"", "not one of"),
        ("dtype = \"f32\"\nnodata = 0.0", "takes no nodata"),
        ("dtype = \"u8\"\nnodata = 300.0", "not a u8 value"),
        ("dtype = \"i16\"\nnodata = 0.5", "not a i16 value"),
    ];
    for (op, why) in cases {
        let text = format!(
            "[[layer]]\nname = \"a\"\nsource = {{ kind = \"cog\", path = \"/a.tif\" }}\n\
             [[layer.op]]\nkind = \"cast\"\n{op}\n"
        );
        let error = Config::parse(&text).expect_err(op);
        assert!(error.contains(why), "{op}: {error}");
    }
}

#[test]
fn a_cast_to_an_integer_without_nodata_refuses_a_band_with_absent_cells() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_cast_stripes(dir.path());
    let config = Config::parse(
        &CAST_LAYER
            .replace("STRIPES_PATH", &path)
            .replace("NODATA", ""),
    )
    .expect("the layer file parses");
    let Err(error) = Layer::build_all(config, 64 << 20, None, None) else {
        panic!("a cast with no nodata built over a band with NaN cells");
    };
    assert!(error.contains("no nodata to mark absent cells"), "{error}");
}

#[test]
fn a_served_layer_of_64_bit_integers_is_refused_when_it_is_opened() {
    let dir = tempfile::tempdir().unwrap();
    let params = CogParams {
        overview_levels: 0,
        format: terrano_core::SampleFormat::I64,
        nodata: None,
        ..cog_params()
    };
    let band = terrano_core::TypedBand::I64 {
        samples: terrano_core::SampleGrid::new(W, H, CELL, vec![i64::MAX; W * H]).unwrap(),
        nodata: None,
    };
    let path = dir.path().join("counts.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    let band = std::slice::from_ref(&band);
    let tile = |_, column, row| terrano_core::typed_tile_bytes(band, column, row, &params);
    terrano_core::write_cog_tiles(W, H, 1, &params, tile, &mut file).unwrap();
    let config = format!(
        r#"
[[layer]]
name = "counts"
source = {{ kind = "cog", path = "{}" }}
gray = {{ min = 0.0, max = 3.0 }}
"#,
        path.display().to_string().replace('\\', "/")
    );
    let config = Config::parse(&config).expect("the layer file parses");
    let Err(error) = Layer::build_all(config, 64 << 20, None, None) else {
        panic!("a layer of 64 bit integers was built for tiles");
    };
    assert!(
        error.contains("counts") && error.contains("Int64"),
        "{error}"
    );
}

#[tokio::test]
async fn a_cog_layer_nodata_becomes_the_sentinel_of_a_file_without_one() {
    let dir = tempfile::tempdir().unwrap();
    let data = (0..W * H)
        .map(|index| 1.0 + ((index % W) / 7 % 2) as f64)
        .collect();
    let raster = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    let params = CogParams {
        overview_levels: 0,
        format: terrano_core::SampleFormat::U8,
        nodata: None,
        ..cog_params()
    };
    let path = dir.path().join("codes.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog(&raster, &params, &mut file).unwrap();
    let app = app(&format!(
        r#"
[[layer]]
name = "codes"
source = {{ kind = "cog", path = "{}", value_kind = "categorical", nodata = 2 }}
gray = {{ min = 0.0, max = 3.0 }}
"#,
        path.display().to_string().replace('\\', "/")
    ));
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, tif) = get(&app, &format!("/tiles/codes/12/{x}/{y}.tif")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&tif));
    let reader = CogReader::open(tif.as_slice()).unwrap();
    let base = &reader.levels()[0];
    assert_eq!(base.sample_format(), terrano_core::SampleFormat::U8);
    assert_eq!(base.nodata(), Some(2.0.into()));
    let read = reader
        .read_window_typed(0, 0, 0, base.width, base.height)
        .unwrap();
    let codes: std::collections::BTreeSet<u8> = match &read[0] {
        terrano_core::TypedBand::U8 { samples, .. } => samples.values().iter().copied().collect(),
        other => panic!("the tile is {}", other.format().name()),
    };
    let expected: std::collections::BTreeSet<u8> = [1, 2].into();
    assert_eq!(codes, expected);
}

#[tokio::test]
async fn pyramid_serves_the_top_zoom_and_builds_each_zoom_below_from_the_one_above() {
    let dir = tempfile::tempdir().unwrap();
    let text = cog_layer_file(dir.path());
    let layers = dir.path().join("layers.toml");
    std::fs::write(&layers, &text).unwrap();
    let out = dir.path().join("tiles");
    let (west, south, east, north) = (7.05, 46.7, 7.5, 46.95);
    let query = geoplumb_server::cli::PyramidQuery {
        bbox: format!("{west},{south},{east},{north}"),
        min_zoom: 8,
        max_zoom: 10,
        t: None,
        part: geoplumb_server::cli::PyramidPart::Shard("0/1".parse().unwrap()),
    };

    let written = geoplumb_server::cli::write_pyramid(&layers, "dem", query, &out)
        .await
        .unwrap();

    let served = app(&text);
    let covered = |z: u8, x: u32, y: u32| {
        let (x0, y0) = tile_of(z, west, north);
        let (x1, y1) = tile_of(z, east, south);
        (x0..=x1).contains(&x) && (y0..=y1).contains(&y)
    };
    let mut expected = 0;
    for z in 8..=10 {
        let (x0, y0) = tile_of(z, west, north);
        let (x1, y1) = tile_of(z, east, south);
        for x in x0..=x1 {
            for y in y0..=y1 {
                expected += 1;
                let file = std::fs::read(out.join(format!("{z}/{x}/{y}.png"))).unwrap();
                let built = match z {
                    10 => {
                        let (status, body) =
                            get(&served, &format!("/tiles/dem/{z}/{x}/{y}.png")).await;
                        assert_eq!(status, StatusCode::OK);
                        body
                    }
                    _ => {
                        let child = |right: u32, down: u32| {
                            let (x, y) = (2 * x + right, 2 * y + down);
                            covered(z + 1, x, y).then(|| {
                                std::fs::read(out.join(format!("{}/{x}/{y}.png", z + 1))).unwrap()
                            })
                        };
                        let children = [[child(0, 0), child(1, 0)], [child(0, 1), child(1, 1)]];
                        geoplumb::encode::png_overview(&children, ValueKind::Continuous).unwrap()
                    }
                };
                assert_eq!(file, built, "tile {z}/{x}/{y}");
            }
        }
    }
    assert_eq!(written, expected);
}

const CLIP_CUTLINE: &str = r#"cutline = "boundary""#;

// the dem plain and clipped to the boundary layer, both over one gray range
fn clip_layer_file(dir: &Path) -> String {
    format!(
        r#"
[[layer]]
name = "boundary"
source = {{ kind = "geojson", path = "{boundary}" }}

[[layer]]
name = "dem"
source = {{ kind = "cog", path = "{dem}" }}
gray = {{ min = 300.0, max = 700.0 }}

[[layer]]
name = "clipped"
source = {{ kind = "cog", path = "{dem}" }}
gray = {{ min = 300.0, max = 700.0 }}

[[layer.op]]
kind = "clip_raster"
{CLIP_CUTLINE}
"#,
        boundary = write_geojson(dir, "boundary.geojson", boundary_geojson()),
        dem = write_dem(dir),
    )
}

#[test]
fn config_parses_a_clip_raster_op_and_checks_its_cutline_layer() {
    let dir = tempfile::tempdir().unwrap();
    let text = clip_layer_file(dir.path());
    let ops_of = |config: &Config| {
        config
            .layers
            .iter()
            .find(|l| l.name == "clipped")
            .unwrap()
            .ops
            .clone()
    };
    match &ops_of(&Config::parse(&text).unwrap())[..] {
        [OpConfig::ClipRaster { cutline, nodata }] => {
            assert_eq!(cutline, "boundary");
            assert_eq!(*nodata, None);
        }
        other => panic!("unexpected ops: {other:?}"),
    }
    let with_nodata = text.replace(CLIP_CUTLINE, &format!("{CLIP_CUTLINE}\nnodata = 255"));
    match &ops_of(&Config::parse(&with_nodata).unwrap())[..] {
        [OpConfig::ClipRaster { nodata, .. }] => assert_eq!(*nodata, Some(255.0)),
        other => panic!("unexpected ops: {other:?}"),
    }

    let missing = text.replace(CLIP_CUTLINE, r#"cutline = "parcels""#);
    let error = Config::parse(&missing).unwrap_err();
    assert!(error.contains("cutline layer parcels"), "{error}");
    let itself = text.replace(CLIP_CUTLINE, r#"cutline = "clipped""#);
    let error = Config::parse(&itself).unwrap_err();
    assert!(error.contains("clip_raster of its own"), "{error}");
}

#[tokio::test]
async fn a_clip_raster_layer_blanks_the_tile_past_its_cutline() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&clip_layer_file(dir.path()));
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, dem) = get(&app, &format!("/tiles/dem/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let (status, clipped) = get(&app, &format!("/tiles/clipped/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let (dem, clipped) = (png_pixels(&dem), png_pixels(&clipped));

    let tile_lon = |tile_x: f64| tile_x / f64::from(1u32 << 12) * 360.0 - 180.0;
    // three dem cells, past where the bilinear warp to web mercator reaches across the cut
    let margin = 0.003;
    let (mut kept, mut blanked) = (0, 0);
    for (index, (dem_pixel, clipped_pixel)) in dem.iter().zip(&clipped).enumerate() {
        let col = index % 256;
        let lon = tile_lon(f64::from(x) + (col as f64 + 0.5) / 256.0);
        assert_eq!(dem_pixel.1, 255, "the dem covers the whole tile");
        if lon < BOUNDARY_MAX_LON - margin {
            kept += 1;
            assert_eq!(clipped_pixel, dem_pixel, "pixel {index} at {lon} is inside");
        } else if lon > BOUNDARY_MAX_LON + margin {
            blanked += 1;
            assert_eq!(clipped_pixel.1, 0, "pixel {index} at {lon} is outside");
        }
    }
    assert!(kept > 0 && blanked > 0, "{kept} kept, {blanked} blanked");
}

fn rpc_layer_file(dir: &Path) -> String {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/rpc_fixture");
    std::fs::copy(fixtures.join("rpc_scene.tif"), dir.join("scene.tif")).unwrap();
    std::fs::copy(fixtures.join("md_dg.RPB"), dir.join("scene.RPB")).unwrap();
    // a window of EGM2008 around the scene, standing in for a DEM
    let dem = fixtures.join("us_nga_egm08_25.tif");
    let toml_path = |path: &Path| path.display().to_string().replace('\\', "/");
    format!(
        r#"
[[layer]]
name = "dem"
source = {{ kind = "cog", path = "{}" }}

[[layer]]
name = "scene"
source = {{ kind = "cog", path = "{}", rpc = {{ dem = "dem", dem_crs = "EPSG:4979", crs = "EPSG:32633" }} }}

[[layer]]
name = "flat"
source = {{ kind = "cog", path = "{}", rpc = {{ height = 100 }} }}
"#,
        toml_path(&dem),
        toml_path(&dir.join("scene.tif")),
        toml_path(&dir.join("scene.tif"))
    )
}

#[test]
fn server_warns_when_no_searched_folder_has_a_proj_grid() {
    let dir = tempfile::tempdir().unwrap();
    let layer_file = dir.path().join("layers.toml");
    let geoid_layers = rpc_layer_file(dir.path()).replacen("EPSG:4979", "EPSG:4326+3855", 1);
    std::fs::write(&layer_file, geoid_layers).unwrap();
    // a taken port ends the server once its layers are open
    let taken_port = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
    let port = taken_port.local_addr().unwrap().port().to_string();
    let user_folder = dir.path().join("user");
    let data_folder = dir.path().join("data");
    for folder in [&user_folder, &data_folder] {
        std::fs::create_dir(folder).unwrap();
        std::fs::write(folder.join("proj.db"), "").unwrap();
    }
    let startup_messages = |data_variable: &str| {
        let output = Command::new(env!("CARGO_BIN_EXE_geoplumb-server"))
            .env_remove("PROJ_DATA")
            .env_remove("PROJ_SKIP_READ_USER_WRITABLE_DIRECTORY")
            .env("PROJ_USER_WRITABLE_DIRECTORY", &user_folder)
            .env(data_variable, &data_folder)
            .env("GEOPLUMB_LAYERS", &layer_file)
            .env("PORT", &port)
            .output()
            .unwrap();
        String::from_utf8(output.stderr).unwrap()
    };
    let grid = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("../geoplumb/tests/rpc_fixture/us_nga_egm08_25.tif");
    let searched = format!(
        "no PROJ grid file in {}, {}.",
        user_folder.display(),
        data_folder.display()
    );
    for (data_variable, folder) in [
        ("PROJ_DATA", &user_folder),
        ("PROJ_DATA", &data_folder),
        ("PROJ_LIB", &data_folder),
    ] {
        let without_grid = startup_messages(data_variable);
        assert_eq!(without_grid.matches(&searched).count(), 1, "{without_grid}");
        assert!(
            without_grid.contains("the DEM CRS"),
            "the geoid layer opened: {without_grid}"
        );
        let mounted = folder.join("us_nga_egm08_25.tif");
        std::fs::copy(&grid, &mounted).unwrap();
        let with_grid = startup_messages(data_variable);
        assert!(!with_grid.contains("PROJ grid"), "{with_grid}");
        assert!(with_grid.contains(&port), "{with_grid}");
        std::fs::remove_file(mounted).unwrap();
    }
}

#[test]
fn config_checks_the_rpc_dem_keys_and_layer() {
    let dir = tempfile::tempdir().unwrap();
    let text = rpc_layer_file(dir.path());
    Config::parse(&text).unwrap();
    let refusals = [
        (
            r#"dem = "dem", dem_crs = "EPSG:4979", "#,
            r#"dem = "dem", "#,
            "no dem_crs",
        ),
        (
            r#"dem = "dem", "#,
            r#"dem = "elevation", "#,
            "dem layer elevation",
        ),
        (
            r#"height = 100"#,
            r#"height = 100, height_scale = 2"#,
            "only with a dem",
        ),
        (
            r#"rpc = { height = 100"#,
            r#"value_kind = "categorical", rpc = { height = 100, resampling = "cubic""#,
            "nearest pixel",
        ),
    ];
    for (from, to, expected) in refusals {
        let error = Config::parse(&text.replacen(from, to, 1)).unwrap_err();
        assert!(error.contains(expected), "{to}: {error}");
    }
    for setting in [
        "op = [{ kind = \"slope\" }]",
        "work_area = { crs = \"EPSG:32632\", region = [0.0, 0.0, 10.0, 10.0], resolution = 1.0 }",
    ] {
        let dem = text.replacen(
            "name = \"dem\"\nsource",
            &format!("name = \"dem\"\n{setting}\nsource"),
            1,
        );
        let error = Config::parse(&dem).unwrap_err();
        assert!(error.contains("no op and no work_area"), "{error}");
    }
}

#[tokio::test]
async fn rpc_layers_serve_tiles_over_their_scene() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&rpc_layer_file(dir.path()));
    // md_dg.RPB's offset point, near the middle of the scene
    let (x, y) = tile_of(16, 12.5798, 41.8791);
    for layer in ["scene", "flat"] {
        let (status, tile) = get(&app, &format!("/tiles/{layer}/16/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{layer}");
        let opaque = png_pixels(&tile)
            .iter()
            .filter(|pixel| pixel.1 == 255)
            .count();
        assert_eq!(opaque, 256 * 256, "{layer}");
    }
}

// west of this longitude the relief fixture holds RELIEF_VALUE, east of it nodata
const RELIEF_EDGE_LON: f64 = 7.34;
const RELIEF_VALUE: f64 = 200.0;
const RELIEF_COLORS: &str = "100 0 0 0\n300 200 100 50\n";
// RELIEF_VALUE lies halfway between the two stops
const RELIEF_MIDPOINT: [u8; 4] = [100, 50, 25, 255];

fn write_relief_fixture(dir: &Path) -> (String, String) {
    let mut data = Vec::with_capacity(W * H);
    for _ in 0..H {
        for col in 0..W {
            let lon = ORIGIN_X + (col as f64 + 0.5) * CELL;
            data.push(if lon < RELIEF_EDGE_LON {
                RELIEF_VALUE
            } else {
                f64::NAN
            });
        }
    }
    let raster = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    let mut buf = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &cog_params(), &mut buf).unwrap();
    let cog = dir.join("relief.tif");
    std::fs::write(&cog, buf.into_inner()).unwrap();
    let colors = dir.join("relief.txt");
    std::fs::write(&colors, RELIEF_COLORS).unwrap();
    let toml_path = |path: &Path| path.display().to_string().replace('\\', "/");
    (toml_path(&cog), toml_path(&colors))
}

fn rgba_pixels(bytes: &[u8]) -> Vec<[u8; 4]> {
    let mut reader = png::Decoder::new(std::io::Cursor::new(bytes))
        .read_info()
        .expect("a png");
    let mut buf = vec![0; reader.output_buffer_size().unwrap()];
    let info = reader.next_frame(&mut buf).unwrap();
    assert_eq!(info.color_type, png::ColorType::Rgba);
    buf[..info.buffer_size()].as_chunks::<4>().0.to_vec()
}

async fn relief_tile(layer_file: &str, layer: &str) -> Vec<[u8; 4]> {
    let app = app(layer_file);
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, content_type, body) =
        get_typed(&app, &format!("/tiles/{layer}/12/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    assert_eq!(content_type, "image/png");
    rgba_pixels(&body)
}

// a z12 tile holds about 33000 pixels on each side of RELIEF_EDGE_LON
const RELIEF_SIDE_PIXELS: usize = 20_000;

#[tokio::test]
async fn a_layer_ending_in_color_relief_serves_rgba_png() {
    let dir = tempfile::tempdir().unwrap();
    let (cog, colors) = write_relief_fixture(dir.path());
    let pixels = relief_tile(
        &format!(
            r#"
[[layer]]
name = "relief"
source = {{ kind = "cog", path = "{cog}" }}

[[layer.op]]
kind = "color_relief"
color_file = "{colors}"
"#
        ),
        "relief",
    )
    .await;
    let opaque: Vec<&[u8; 4]> = pixels.iter().filter(|pixel| pixel[3] == 255).collect();
    assert!(opaque.len() > RELIEF_SIDE_PIXELS, "{} opaque", opaque.len());
    // the warp to web mercator blends colour bands only beside transparent pixels
    assert!(opaque.iter().all(|pixel| **pixel == RELIEF_MIDPOINT));
    let transparent = pixels
        .iter()
        .filter(|pixel| **pixel == [0, 0, 0, 0])
        .count();
    assert!(
        transparent > RELIEF_SIDE_PIXELS,
        "{transparent} transparent"
    );
}

#[tokio::test]
async fn a_ramp_colours_a_single_band_layer_as_rgba_png() {
    let dir = tempfile::tempdir().unwrap();
    let (cog, colors) = write_relief_fixture(dir.path());
    let pixels = relief_tile(
        &format!(
            r#"
[[layer]]
name = "ramped"
source = {{ kind = "cog", path = "{cog}" }}
ramp = "{colors}"
"#
        ),
        "ramped",
    )
    .await;
    let midpoint = pixels
        .iter()
        .filter(|pixel| **pixel == RELIEF_MIDPOINT)
        .count();
    let transparent = pixels
        .iter()
        .filter(|pixel| **pixel == [0, 0, 0, 0])
        .count();
    assert!(midpoint > RELIEF_SIDE_PIXELS, "{midpoint} coloured");
    assert!(
        transparent > RELIEF_SIDE_PIXELS,
        "{transparent} transparent"
    );
    assert_eq!(midpoint + transparent, pixels.len());
}

#[test]
fn color_relief_and_ramp_layers_refuse_what_they_cannot_colour() {
    let dir = tempfile::tempdir().unwrap();
    let (cog, colors) = write_relief_fixture(dir.path());
    let percent = dir.path().join("percent.txt");
    std::fs::write(&percent, "0% black\n100% white\n").unwrap();
    let percent = percent.display().to_string().replace('\\', "/");
    let mauve = dir.path().join("mauve.txt");
    std::fs::write(&mauve, "0 mauve\n").unwrap();
    let mauve = mauve.display().to_string().replace('\\', "/");
    let layer = |tail: String| {
        format!(
            "[[layer]]\nname = \"relief\"\nsource = {{ kind = \"cog\", path = \"{cog}\" }}\n{tail}"
        )
    };
    let relief_op =
        |file: &str| format!("\n[[layer.op]]\nkind = \"color_relief\"\ncolor_file = \"{file}\"\n");
    let error = |tail: String| Config::parse(&layer(tail)).unwrap_err();

    let followed = format!("{}\n[[layer.op]]\nkind = \"slope\"\n", relief_op(&colors));
    assert!(error(followed).contains("last op"));
    let with_gray = format!("gray = {{ min = 0.0, max = 1.0 }}\n{}", relief_op(&colors));
    assert!(error(with_gray).contains("no gray or ramp"));
    let both = format!("ramp = \"{colors}\"\ngray = {{ min = 0.0, max = 1.0 }}\n");
    assert!(error(both).contains("both gray and ramp"));
    assert!(error(format!("ramp = \"{percent}\"\n")).contains("percent stops"));
    assert!(error(relief_op(&percent)).contains("min and max"));
    assert!(error(relief_op(&mauve)).contains("unknown colour name"));

    let ranged = format!(
        "{}selection = \"nearest\"\nrange = {{ min = 0.0, max = 1.0 }}\n",
        relief_op(&percent)
    );
    let config = Config::parse(&layer(ranged)).unwrap();
    assert!(matches!(
        config.layers[0].ops[0],
        OpConfig::ColorRelief {
            selection: ColorSelectionConfig::Nearest,
            range: Some(_),
            ..
        }
    ));
}

fn write_land_cover_labels(dir: &Path) -> String {
    let square = |class: u8, west: f64| {
        let east = west + 0.05;
        format!(
            r#"{{"type":"Feature","properties":{{"cover":{class}}},"geometry":{{"type":"Polygon","coordinates":[[[{west},46.85],[{east},46.85],[{east},46.9],[{west},46.9],[{west},46.85]]]}}}}"#
        )
    };
    let path = dir.join("cover.geojson");
    let json = format!(
        r#"{{"type":"FeatureCollection","features":[{},{}]}}"#,
        square(1, 7.05),
        square(2, 7.25)
    );
    std::fs::write(&path, json).unwrap();
    path.display().to_string().replace('\\', "/")
}

fn classifier_layer_file(dem: &str, labels: &str) -> String {
    format!(
        r#"
[[layer]]
name = "cover"
source = {{ kind = "cog", path = "{dem}" }}
gray = {{ min = 1.0, max = 2.0 }}

[[layer.op]]
kind = "classifier"
labels = {{ kind = "geojson", path = "{labels}" }}
property = "cover"
crs = "EPSG:4326"
resolution = {CELL}
trees = 10
"#
    )
}

#[tokio::test]
async fn a_classifier_layer_serves_its_label_classes_as_a_tile() {
    let dir = tempfile::tempdir().unwrap();
    let text = classifier_layer_file(&write_dem(dir.path()), &write_land_cover_labels(dir.path()));
    let layers = Layer::build_all(Config::parse(&text).unwrap(), 64 << 20, None, None).unwrap();
    let app = router(layers, None);
    // a zoom 10 tile spans lon 7.03 to 7.38, both label squares
    let (x, y) = tile_of(10, 7.2, 46.87);
    let (status, body) = get(&app, &format!("/tiles/cover/10/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK);
    let grays = opaque_grays(&body);
    assert!(grays.contains(&0) && grays.contains(&255), "{grays:?}");
    assert!(grays.iter().all(|g| *g == 0 || *g == 255), "{grays:?}");
}

fn saved_training(disk: &Path, kind: &str) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(disk)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| {
            let name = path.file_name().unwrap().to_string_lossy();
            name.starts_with(&format!("{kind}-")) && name.ends_with(".json")
        })
        .collect()
}

async fn cover_tile(text: &str, disk: &Path) -> Vec<u8> {
    let layers =
        Layer::build_all(Config::parse(text).unwrap(), 64 << 20, Some(disk), None).unwrap();
    let (x, y) = tile_of(10, 7.2, 46.87);
    get(
        &router(layers, None),
        &format!("/tiles/cover/10/{x}/{y}.png"),
    )
    .await
    .1
}

#[tokio::test]
async fn a_classifier_layer_reuses_the_forest_saved_in_the_disk_cache() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let text = classifier_layer_file(&write_dem(dir.path()), &write_land_cover_labels(dir.path()));

    let trained = cover_tile(&text, &disk).await;
    let saved = saved_training(&disk, "classifier");
    assert_eq!(saved.len(), 1, "{saved:?}");
    assert_eq!(cover_tile(&text, &disk).await, trained);

    cover_tile(&text.replace("trees = 10", "trees = 11"), &disk).await;
    assert_eq!(saved_training(&disk, "classifier").len(), 2);

    std::fs::write(&saved[0], "not a forest").unwrap();
    let error = Layer::build_all(Config::parse(&text).unwrap(), 64 << 20, Some(&disk), None)
        .err()
        .expect("the saved forest is read, not retrained over");
    assert!(error.contains(&saved[0].display().to_string()), "{error}");
}

#[tokio::test]
async fn a_classifier_layer_trains_again_on_a_dem_rewritten_with_the_same_layout() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let dem = dir.path().join("dem.tif");
    let text = classifier_layer_file(
        &dem.display().to_string().replace('\\', "/"),
        &write_land_cover_labels(dir.path()),
    );
    let uncompressed = CogParams {
        compression: Compression::None,
        ..cog_params()
    };
    for (lift, seconds, trainings) in [(0.0, 1_000, 1), (1000.0, 2_000, 2)] {
        let heights = dem_values().iter().map(|height| height + lift).collect();
        let raster = Raster::from_vec(W, H, heights, CELL, f64::NAN).unwrap();
        let mut file = std::fs::File::create(&dem).unwrap();
        write_cog(&raster, &uncompressed, &mut file).unwrap();
        let modified = std::time::UNIX_EPOCH + std::time::Duration::from_secs(seconds);
        file.set_modified(modified).unwrap();

        cover_tile(&text, &disk).await;
        assert_eq!(saved_training(&disk, "classifier").len(), trainings);
    }
}

fn clustered_components_layer_file(dem: &str, clusters: usize) -> String {
    format!(
        r#"
[[layer]]
name = "cover"
source = {{ kind = "cog", path = "{dem}" }}
gray = {{ min = 0.0, max = 2.0 }}

[[layer.op]]
kind = "pca"
crs = "EPSG:4326"
region = [7.05, 46.8, 7.35, 46.95]
resolution = {CELL}
components = 1

[[layer.op]]
kind = "kmeans"
crs = "EPSG:4326"
region = [7.05, 46.8, 7.35, 46.95]
resolution = {CELL}
clusters = {clusters}
"#
    )
}

#[tokio::test]
async fn kmeans_clusters_the_components_of_a_pca_before_it() {
    let dir = tempfile::tempdir().unwrap();
    let disk = dir.path().join("disk");
    let text = clustered_components_layer_file(&write_dem(dir.path()), 3);

    let trained = cover_tile(&text, &disk).await;
    let mut grays = opaque_grays(&trained);
    grays.sort_unstable();
    grays.dedup();
    assert_eq!(grays, [0, 128, 255]);
    assert_eq!(saved_training(&disk, "pca").len(), 1);
    assert_eq!(saved_training(&disk, "kmeans").len(), 1);
    assert_eq!(cover_tile(&text, &disk).await, trained);
}

#[test]
fn kmeans_takes_2_to_255_clusters() {
    for clusters in [1, 256] {
        let text = clustered_components_layer_file("/data/dem.tif", clusters);
        let message = Config::parse(&text).unwrap_err();
        assert!(message.contains("2 to 255 clusters"), "{message}");
    }
}

#[test]
fn a_classifier_in_a_fanin_input_fails_to_parse() {
    let text = r#"
[[layer]]
name = "cover"
fanin = { kind = "mosaic" }
gray = { min = 1.0, max = 2.0 }

[[layer.input]]
source = { kind = "cog", path = "/data/dem.tif" }

[[layer.input.op]]
kind = "classifier"
labels = { kind = "geojson", path = "/data/cover.geojson" }
property = "cover"
crs = "EPSG:4326"
resolution = 0.001

[[layer.input]]
source = { kind = "cog", path = "/data/dem.tif" }
"#;
    let message = Config::parse(text).unwrap_err();
    assert!(message.contains("layer's own ops"), "{message}");
}

#[test]
fn info_on_a_sentinel2_product_lists_its_bands_and_scaling() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/sentinel2_fixture");
    let dir = tempfile::tempdir().unwrap();
    let product = dir.path().join("S2B_MSIL2A.SAFE");
    let granule = product.join("GRANULE/L2A_T32TMT_A050713_20261121T102751");
    std::fs::create_dir_all(&granule).unwrap();
    for (name, directory) in [("MTD_MSIL2A.xml", &product), ("MTD_TL.xml", &granule)] {
        std::fs::copy(fixture.join("L2A").join(name), directory.join(name)).unwrap();
    }
    let info = geoplumb_server::info::file_info(&product, None).unwrap();
    for line in [
        "level: L2A",
        "satellite: Sentinel-2B",
        "processing baseline: 05.13",
        "crs: EPSG:32632",
        "saturated count: 32767",
        "- B04: 264 x 264, geotransform: 399960, 10, 0, 5300040, 0, -10, offset -1000, quantification value 10000, image file missing",
        "- WVP: 264 x 264, geotransform: 399960, 10, 0, 5300040, 0, -10, offset 0, quantification value 1000, image file missing",
        "- SCL: 132 x 132, geotransform: 399960, 20, 0, 5300040, 0, -20, class codes, image file missing",
    ] {
        assert!(info.lines().any(|found| found == line), "{line} in {info}");
    }
    assert!(!info.contains("B10"), "{info}");

    let layer = |bands: &str| {
        let path = product.display().to_string().replace('\\', "/");
        format!(
            "[[layer]]\nname = \"scene\"\ngray = {{ min = 0, max = 1 }}\nsource = {{ kind = \"sentinel2\", path = \"{path}\", bands = {bands} }}\n"
        )
    };
    assert!(Config::parse(&layer(r#"["B04", "B8A", "SCL"]"#)).is_ok());
    let error = Config::parse(&layer(r#"["B13"]"#)).unwrap_err();
    assert!(error.contains("B13") && error.contains("B8A"), "{error}");
}

// the sentinel1 fixture's annotation over an image of its first 64 by 48 pixels, each of amplitude 1000
fn write_sentinel1_product(directory: &Path) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/sentinel1_fixture");
    for name in [
        "manifest.safe",
        "annotation/iw-vv.xml",
        "annotation/calibration/calibration-iw-vv.xml",
        "annotation/calibration/noise-iw-vv.xml",
    ] {
        let text = std::fs::read_to_string(fixture.join(name))
            .unwrap()
            .replace(">26270<", ">64<")
            .replace(">16682<", ">48<");
        let path = directory.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let amplitudes = Raster::from_vec(64, 48, vec![1000.0; 64 * 48], 1.0, f64::NAN).unwrap();
    let mut image = std::io::Cursor::new(Vec::new());
    write_cog(&amplitudes, &cog_params(), &mut image).unwrap();
    std::fs::create_dir(directory.join("measurement")).unwrap();
    std::fs::write(directory.join("measurement/iw-vv.tiff"), image.into_inner()).unwrap();
}

#[tokio::test]
async fn a_sentinel1_layer_serves_the_backscatter_of_its_product() {
    let dir = tempfile::tempdir().unwrap();
    let product = dir.path().join("S1A_IW_GRDH.SAFE");
    write_sentinel1_product(&product);
    let layer = |gray: &str, options: &str| {
        format!(
            r#"
[[layer]]
name = "sigma0"
gray = {gray}
source = {{ kind = "sentinel1", path = "{}", {options} }}
"#,
            product.display().to_string().replace('\\', "/")
        )
    };
    let options = r#"polarisations = ["VV"], calibration = "sigma0", ortho = { height = 700 }"#;
    // the image's first pixel is at 5.7925 east and 45.4189 north, its lines go north, and its sigma0 is about 2.27
    let (x, y) = tile_of(18, 5.7957, 45.4217);
    for (gray, bright) in [
        ("{ min = 0, max = 2.2 }", true),
        ("{ min = 2.4, max = 4 }", false),
    ] {
        let app = app(&layer(gray, options));
        let (status, tile) = get(&app, &format!("/tiles/sigma0/18/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&tile));
        let pixels = png_pixels(&tile);
        let expected = if bright { 255 } else { 0 };
        assert!(
            pixels.iter().all(|&pixel| pixel == (expected, 255)),
            "{:?}",
            &pixels[..4]
        );
    }

    let info = geoplumb_server::info::file_info(&product, None).unwrap();
    for line in [
        "mode: IW",
        "processor: IPF 004.00",
        "polarisations: VV",
        "size: 64 x 48",
    ] {
        assert!(info.lines().any(|found| found == line), "{line} in {info}");
    }

    let two_locations = r#"url = "https://example.com/S1A.SAFE", polarisations"#;
    let signed_path = r#"sas_token = { url = "https://example.com/token", storage_host = "example.com" }, polarisations"#;
    for (from, to, expected) in [
        (
            "polarisations",
            two_locations,
            "exactly one of path, url and item",
        ),
        ("polarisations", signed_path, "a url or an item"),
        ("height = 700", "resolution = 0", "no pixel size"),
        (r#"["VV"]"#, r#"["VV", "VV"]"#, "each polarisation"),
        (r#"["VV"]"#, "[]", "each polarisation"),
        ("height = 700", r#"dem = "dem""#, "ortho names a dem"),
    ] {
        let text = layer("{ min = 0, max = 1 }", &options.replace(from, to));
        let error = Config::parse(&text).unwrap_err();
        assert!(error.contains(expected), "{to}: {error}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_sentinel1_layer_over_a_url_serves_the_tile_of_its_path_on_the_named_grid() {
    let dir = tempfile::tempdir().unwrap();
    write_sentinel1_product(dir.path());
    let name = "s1a-iw-grd-vv-1-2-3-4-001";
    let mut files = std::collections::HashMap::new();
    let mut objects = String::new();
    for (folder, table, extension) in [
        ("annotation", "", "xml"),
        ("annotation/calibration", "calibration-", "xml"),
        ("annotation/calibration", "noise-", "xml"),
        ("measurement", "", "tiff"),
    ] {
        let short = format!("{folder}/{table}iw-vv.{extension}");
        files.insert(
            short.clone(),
            std::fs::read(dir.path().join(short)).unwrap(),
        );
        objects += &format!(
            r#"<dataObject><byteStream><fileLocation href="./{folder}/{table}{name}.{extension}"/></byteStream></dataObject>"#
        );
    }
    let manifest = std::fs::read_to_string(dir.path().join("manifest.safe")).unwrap();
    let manifest = manifest.replace(
        "</ns0:XFDU>",
        &format!("<dataObjectSection>{objects}</dataObjectSection></ns0:XFDU>"),
    );
    files.insert("manifest.safe".into(), manifest.into_bytes());
    let hosted = hosted_directory::HostedDirectory::new(files, true);
    let base = hosted_directory::host_directory(hosted.clone()).await;

    let orbit =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/sentinel1_fixture/orbit.EOF");
    let toml_path = |path: &Path| path.display().to_string().replace('\\', "/");
    let layer = |location: String| {
        format!(
            r#"
[[layer]]
name = "sigma0"
gray = {{ min = 0, max = 4 }}
source = {{ kind = "sentinel1", {location}, orbit = "{}", polarisations = ["VV"], calibration = "sigma0", ortho = {{ height = 700, crs = "EPSG:32631", resolution = 10 }} }}
"#,
            toml_path(&orbit)
        )
    };
    let over_url = layer(format!(
        r#"url = "{base}/files", sas_token = {{ url = "{base}/token", storage_host = "{}" }}"#,
        base.trim_start_matches("http://")
    ));
    // tokio panics when RemoteRange blocks on its runtime from inside this one
    let url_app = tokio::task::spawn_blocking(move || app(&over_url))
        .await
        .unwrap();
    let path_app = app(&layer(format!(r#"path = "{}""#, toml_path(dir.path()))));
    let (x, y) = tile_of(18, 5.7957, 45.4217);
    let uri = format!("/tiles/sigma0/18/{x}/{y}.png");
    let (status, from_url) = get(&url_app, &uri).await;
    assert_eq!(status, StatusCode::OK);
    assert!(opaque_pixels(&from_url) > 0, "the tile rendered nothing");
    assert_eq!(from_url, get(&path_app, &uri).await.1);
}

#[tokio::test]
async fn a_geomorphon_search_over_1000_cells_answers_400_with_the_longest_that_fits() {
    let dir = tempfile::tempdir().unwrap();
    let layer_file = format!(
        r#"
[[layer]]
name = "landforms"
source = {{ kind = "cog", path = "{}" }}
gray = {{ min = 1.0, max = 10.0 }}

[[layer.op]]
kind = "geomorphon"
search_metres = 100000.0
flatness_degrees = 1.0
"#,
        write_dem(dir.path())
    );
    let app = app(&layer_file);
    let (x, y) = tile_of(12, 7.3, 46.8);
    let (status, body) = get(&app, &format!("/tiles/landforms/12/{x}/{y}.png")).await;
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains("search_metres = 100000"), "{message}");
    let longest = message.split("fits is ").nth(1).unwrap();
    let longest: f64 = longest.trim_end_matches(" m").parse().unwrap();
    let cell_metres = CELL * 111_319.5 * 46.8f64.to_radians().cos();
    assert!(
        (longest / (1000.0 * cell_metres) - 1.0).abs() < 1e-3,
        "{message}"
    );

    // the coarser level has cells twice as wide or more, so the search fits
    let (x, y) = tile_of(9, 7.3, 46.8);
    let (status, body) = get(&app, &format!("/tiles/landforms/9/{x}/{y}.png")).await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
}

const LEAST_COST_START: [f64; 2] = [7.32, 46.76];
const LEAST_COST_DESTINATION: [f64; 2] = [7.35, 46.78];

const LEAST_COST: &str = r#"
[[layer]]
name = "building-cost"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 10000.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "reclassify"
classes = [{ min = 0.0, max = 10000.0, value = 2.0 }]

[[layer.op]]
kind = "cumulative_cost"
starts = [START]

[[layer]]
name = "pipeline"
source = { kind = "cog", path = "COG_PATH" }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "reclassify"
classes = [{ min = 0.0, max = 10000.0, value = 2.0 }]

[[layer.op]]
kind = "least_cost_path"
starts = [START]
destination = DESTINATION

[[layer]]
name = "minutes-on-foot"
source = { kind = "cog", path = "COG_PATH" }
gray = { min = 0.0, max = 60.0 }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "walking_time"
starts = [START]

[[layer.op]]
kind = "bandmath"
expr = "b0 / 60"
min = 0.0
max = 60.0

[[layer]]
name = "trail"
source = { kind = "cog", path = "COG_PATH" }
work_area = { crs = "EPSG:32632", region = REGION, resolution = 100.0 }

[[layer.op]]
kind = "least_cost_path"
minimize = "walking_time"
starts = [START]
destination = DESTINATION
"#;

fn least_cost_layer_file(cog_path: &str) -> String {
    LEAST_COST
        .replace("COG_PATH", cog_path)
        .replace("REGION", &format!("{:?}", hydrology_region()))
        .replace("START", &format!("{LEAST_COST_START:?}"))
        .replace("DESTINATION", &format!("{LEAST_COST_DESTINATION:?}"))
}

#[tokio::test]
async fn least_cost_layers_serve_costs_as_cells_and_the_path_as_a_line() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(&least_cost_layer_file(&write_dem(dir.path())));
    let to_utm = projicio_core::Transform::new("EPSG:4326", "EPSG:32632").unwrap();
    let [start, destination] = [LEAST_COST_START, LEAST_COST_DESTINATION].map(|[lon, lat]| {
        to_utm
            .convert(projicio_core::Coord3d::new(lon, lat, 0.0))
            .unwrap()
    });
    let distance = (destination.x - start.x).hypot(destination.y - start.y);

    let (x, y) = hydrology_tile();
    let mut path_totals = Vec::new();
    for (layer, property) in [("pipeline", "cost"), ("trail", "walking_time")] {
        let (status, body) = get(&app, &format!("/tiles/{layer}/12/{x}/{y}.mvt")).await;
        assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
        let features = decoded_layer(&body, layer).features;
        assert_eq!(features.len(), 1, "{features:?}");
        assert!(matches!(features[0].geometry, TileGeometry::Lines(_)));
        match features[0].attributes.get(property) {
            Some(AttributeValue::Number(total)) => path_totals.push(*total),
            other => panic!("{property} is {other:?}"),
        }
    }
    // cells are about 100 m wide and the 16 moves add 2.8% at most
    let within = |total: f64, per_metre: f64| {
        let detour = total / per_metre / distance;
        assert!((0.94..1.08).contains(&detour), "{total} over {distance} m");
    };
    within(path_totals[0], 2.0);
    // the dem climbs at most 3 m in 100
    assert!(
        (0.66..0.90).contains(&(path_totals[1] / distance)),
        "{} seconds over {distance} m",
        path_totals[1]
    );

    let maximum = |values: Vec<f64>| values.into_iter().fold(0.0, f64::max);
    let costs = tile_band(&app, &format!("/tiles/building-cost/12/{x}/{y}.tif")).await;
    assert!(maximum(costs) > path_totals[0]);
    let minutes = tile_band(&app, &format!("/tiles/minutes-on-foot/12/{x}/{y}.tif")).await;
    assert!((path_totals[1] / 60.0..120.0).contains(&maximum(minutes)));
}

const NODATA_WALL_COLUMNS: std::ops::Range<usize> = 332..338;
const LON_LAT_ON_THE_WALL: [f64; 2] = [7.335, 46.77];

fn write_cost_with_a_wall(dir: &Path) -> String {
    let data = (0..W * H)
        .map(|index| match NODATA_WALL_COLUMNS.contains(&(index % W)) {
            true => f64::NAN,
            false => 1.0,
        })
        .collect();
    let raster = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    let path = dir.join("wall.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog(&raster, &cog_params(), &mut file).unwrap();
    path.display().to_string().replace('\\', "/")
}

fn searched_layer_file(cog_path: &str, ops: &str) -> String {
    format!(
        r#"
[[layer]]
name = "searched"
source = {{ kind = "cog", path = "{cog_path}" }}
work_area = {{ crs = "EPSG:32632", region = {:?}, resolution = 100.0 }}
{ops}
"#,
        hydrology_region()
    )
}

fn cumulative_cost_op(start: [f64; 2]) -> String {
    format!(
        r#"
[[layer.op]]
kind = "cumulative_cost"
starts = [{start:?}]"#
    )
}

fn path_op(destination: [f64; 2]) -> String {
    format!(
        r#"
[[layer.op]]
kind = "least_cost_path"
starts = [{LEAST_COST_START:?}]
destination = {destination:?}"#
    )
}

const SEARCHED_GRAY: &str = "gray = { min = 0.0, max = 1.0 }";

const BURNED_PATH: &str = r#"
[[layer.op]]
kind = "rasterize"
burn = { property = "cost" }
"#;

async fn assert_tile_export_and_zonal_answer(
    text: &str,
    export_dir: &Path,
    expected: StatusCode,
    reason: &str,
) {
    let config = Config::parse(text).unwrap();
    let layers = Layer::build_all(config, 64 << 20, None, None).unwrap();
    let app = router(layers, Some(export_dir.to_path_buf()));
    let (x, y) = hydrology_tile();
    let tile = get(&app, &format!("/tiles/searched/12/{x}/{y}.png")).await;
    let [min_x, min_y, max_x, max_y] = hydrology_region();
    let export = get(
        &app,
        &format!(
            "/export/searched?bbox={min_x},{min_y},{max_x},{max_y}&crs=EPSG:32632&resolution=100"
        ),
    )
    .await;
    let zonal = zonal_over_the_region(&app, "searched").await;
    for (route, (status, body)) in [("tile", tile), ("export", export), ("zonal", zonal)] {
        let message = String::from_utf8_lossy(&body);
        assert_eq!(status, expected, "{route}: {message}");
        assert!(message.contains(reason), "{route}: {message}");
    }
}

async fn zonal_over_the_region(app: &Router, layer: &str) -> (StatusCode, Vec<u8>) {
    let window = serde_json::json!({
        "type": "FeatureCollection",
        "features": [],
        "bbox": [HYDROLOGY_LON.0, HYDROLOGY_LAT.0, HYDROLOGY_LON.1, HYDROLOGY_LAT.1],
        "resolution": 100.0,
    });
    let request = Request::builder()
        .method("POST")
        .uri(format!("/zonal/{layer}"))
        .header(axum::http::header::CONTENT_TYPE, "application/json")
        .body(Body::from(window.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    (status, body.to_vec())
}

#[tokio::test]
async fn a_least_cost_start_on_nodata_answers_400() {
    let dir = tempfile::tempdir().unwrap();
    let cost = write_cost_with_a_wall(dir.path());
    assert_tile_export_and_zonal_answer(
        &searched_layer_file(
            &cost,
            &format!("{SEARCHED_GRAY}{}", cumulative_cost_op(LON_LAT_ON_THE_WALL)),
        ),
        dir.path(),
        StatusCode::BAD_REQUEST,
        "least cost search: the start at",
    )
    .await;
}

#[tokio::test]
async fn a_least_cost_destination_on_nodata_answers_400() {
    let dir = tempfile::tempdir().unwrap();
    let cost = write_cost_with_a_wall(dir.path());
    let ops = format!("{SEARCHED_GRAY}{}", path_op(LON_LAT_ON_THE_WALL));
    assert_tile_export_and_zonal_answer(
        &format!("{}{BURNED_PATH}", searched_layer_file(&cost, &ops)),
        dir.path(),
        StatusCode::BAD_REQUEST,
        "least cost search: the destination at",
    )
    .await;
}

#[tokio::test]
async fn an_unreachable_least_cost_destination_answers_400() {
    let dir = tempfile::tempdir().unwrap();
    let cost = write_cost_with_a_wall(dir.path());
    let path = path_op(LEAST_COST_DESTINATION);
    let app = app(&searched_layer_file(&cost, &path));
    let reason = "nodata cells separate the destination";
    let (x, y) = hydrology_tile();
    let (status, body) = get(&app, &format!("/tiles/searched/12/{x}/{y}.mvt")).await;
    let message = String::from_utf8_lossy(&body);
    assert_eq!(status, StatusCode::BAD_REQUEST, "{message}");
    assert!(message.contains(reason), "{message}");

    let burned = searched_layer_file(&cost, &format!("{SEARCHED_GRAY}{path}"));
    assert_tile_export_and_zonal_answer(
        &format!("{burned}{BURNED_PATH}"),
        dir.path(),
        StatusCode::BAD_REQUEST,
        reason,
    )
    .await;
}

#[tokio::test]
async fn a_negative_or_infinite_least_cost_input_answers_400() {
    const UTM_CELL: f64 = 100.0;
    let dir = tempfile::tempdir().unwrap();
    let [min_x, _, _, max_y] = hydrology_region();
    let raster = Raster::from_vec(W, H, vec![1.0; W * H], UTM_CELL, f64::NAN).unwrap();
    // resampling turns infinite cells into nodata, so the source is on the grid of the search
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: min_x - 10.0 * UTM_CELL,
        origin_y: max_y + 10.0 * UTM_CELL,
        pixel_width: UTM_CELL,
        pixel_height: UTM_CELL,
        ..cog_params()
    };
    let cost = dir.path().join("utm.tif");
    let mut file = std::fs::File::create(&cost).unwrap();
    write_cog(&raster, &params, &mut file).unwrap();
    let cost = cost.display().to_string().replace('\\', "/");
    let search = cumulative_cost_op(LEAST_COST_START);
    let walk = search.replace("cumulative_cost", "walking_time");
    for (expression, op, reason) in [
        ("0 - b0", &search, "a cost has to be finite and at least 0"),
        ("b0 / 0", &search, "a cost has to be finite and at least 0"),
        ("b0 / 0", &walk, "an elevation has to be finite"),
    ] {
        let ops = format!(
            r#"{SEARCHED_GRAY}

[[layer.op]]
kind = "bandmath"
expr = "{expression}"
min = 0.0
max = 1.0
{op}"#
        );
        assert_tile_export_and_zonal_answer(
            &searched_layer_file(&cost, &ops),
            dir.path(),
            StatusCode::BAD_REQUEST,
            reason,
        )
        .await;
    }
}

#[tokio::test]
async fn a_source_on_the_grid_of_its_work_area_keeps_infinite_cells() {
    let dir = tempfile::tempdir().unwrap();
    let mut heights = vec![100.0; WALLED_VALLEY_SIDE * WALLED_VALLEY_SIDE];
    heights[5 * WALLED_VALLEY_SIDE + 5] = f64::INFINITY;
    let dem = write_walled_valley_grid(&dir.path().join("spike.tif"), heights);
    let formula = r#"
min = 0.0
max = 1.0
expr = "b0"
"#;
    let layer = walled_valley_layer(&dem, "copy", "bandmath", formula);
    let app = walled_valley_app(&layer, dir.path());
    let copy = walled_valley_export(&app, "copy").await;
    assert_eq!(copy[5 * WALLED_VALLEY_SIDE + 5], f64::INFINITY);
}

#[tokio::test]
async fn a_failed_read_under_a_least_cost_search_answers_500() {
    let dir = tempfile::tempdir().unwrap();
    let cut_off = dir.path().join("cut-off.tif");
    let cog = dem_cog();
    std::fs::write(&cut_off, &cog[..cog.len() / 4]).unwrap();
    let path = cut_off.display().to_string().replace('\\', "/");
    let ops = format!("{SEARCHED_GRAY}{}", cumulative_cost_op(LEAST_COST_START));
    assert_tile_export_and_zonal_answer(
        &searched_layer_file(&path, &ops),
        dir.path(),
        StatusCode::INTERNAL_SERVER_ERROR,
        "",
    )
    .await;
}

#[tokio::test]
async fn a_table_dropped_after_startup_answers_500() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_parcels_gpkg(dir.path());
    let app = app(&gpkg_layer_file(&path));
    rusqlite::Connection::open(&path)
        .unwrap()
        .execute_batch(&format!("DROP TABLE {}", gpkg_fixture::TABLE))
        .unwrap();
    let (x, y) = tile_of(12, 7.3, 46.8);
    let tile = get(&app, &format!("/tiles/parcels/12/{x}/{y}.png")).await;
    let zonal = zonal_over_the_region(&app, "parcels").await;
    for (route, (status, body)) in [("tile", tile), ("zonal", zonal)] {
        let message = String::from_utf8_lossy(&body);
        assert_eq!(
            status,
            StatusCode::INTERNAL_SERVER_ERROR,
            "{route}: {message}"
        );
        assert!(message.contains("source read failed"), "{route}: {message}");
    }
}

fn cog_of_columns(elevation: impl Fn(usize) -> f64) -> Vec<u8> {
    let data = (0..W * H).map(|index| elevation(index % W)).collect();
    let raster = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    let mut cog = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &cog_params(), &mut cog).unwrap();
    cog.into_inner()
}

#[tokio::test]
async fn a_rounded_ridge_bends_down_its_slope_and_not_along_its_contours() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("ridge.tif");
    let metres_per_column = CELL * 111_319.5 * 46.8f64.to_radians().cos();
    // the second derivative is 2e-6 per metre and the slope is under 0.05
    let elevation = |col: usize| -1e-6 * ((col as f64 - 300.0) * metres_per_column).powi(2);
    std::fs::write(&path, cog_of_columns(elevation)).unwrap();
    let path = path.display().to_string().replace('\\', "/");
    let layers = ["profile", "tangential"].map(|curvature| {
        format!(
            r#"
[[layer]]
name = "{curvature}"
source = {{ kind = "cog", path = "{path}" }}
gray = {{ min = -4e-6, max = 4e-6 }}

[[layer.op]]
kind = "{curvature}_curvature"
"#
        )
    });
    let app = app(&layers.concat());
    let (x, y) = tile_of(12, 7.4, 46.8);
    for (layer, expected) in [("profile", 190..=192), ("tangential", 127..=128)] {
        let (status, png) = get(&app, &format!("/tiles/{layer}/12/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{layer}");
        let grays = opaque_grays(&png);
        assert!(!grays.is_empty(), "{layer}");
        let outside = grays.iter().find(|gray| !expected.contains(*gray));
        assert_eq!(outside, None, "{layer}");
    }
}

#[tokio::test]
async fn a_smoothed_terrain_has_no_roughness_left() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("noise.tif");
    let elevation = |col: usize| if col.is_multiple_of(2) { 101.0 } else { 99.0 };
    std::fs::write(&path, cog_of_columns(elevation)).unwrap();
    let path = path.display().to_string().replace('\\', "/");
    let smoothing = "[[layer.op]]\nkind = \"smooth_terrain\"\nlargest_change_metres = 5.0\n";
    let layers = [("noisy", ""), ("smooth", smoothing)].map(|(name, smoothing)| {
        format!(
            r#"
[[layer]]
name = "{name}"
source = {{ kind = "cog", path = "{path}" }}
gray = {{ min = 0.0, max = 2.0 }}

{smoothing}
[[layer.op]]
kind = "roughness"
"#
        )
    });
    let app = app(&layers.concat());
    let (x, y) = tile_of(12, 7.4, 46.8);
    for (layer, expected) in [("noisy", 254..=255), ("smooth", 0..=3)] {
        let (status, png) = get(&app, &format!("/tiles/{layer}/12/{x}/{y}.png")).await;
        assert_eq!(status, StatusCode::OK, "{layer}");
        let grays = opaque_grays(&png);
        assert!(!grays.is_empty(), "{layer}");
        let outside = grays.iter().find(|gray| !expected.contains(*gray));
        assert_eq!(outside, None, "{layer}");
    }
}

#[tokio::test]
async fn a_geomorphon_layer_serves_only_the_colours_of_its_landforms() {
    let dir = tempfile::tempdir().unwrap();
    let toml_path = |name: &str| {
        let path = dir.path().join(name);
        path.display().to_string().replace('\\', "/")
    };
    // parallel ridges 20 columns apart, 10 m per column from crest to valley
    let elevation = |col: usize| 10.0 * (col % 20).abs_diff(10) as f64;
    std::fs::write(toml_path("ridges.tif"), cog_of_columns(elevation)).unwrap();
    let ramp = include_str!("../../../examples/landforms.txt");
    std::fs::write(toml_path("landforms.txt"), ramp).unwrap();
    let layer_file = format!(
        r#"
[[layer]]
name = "landforms"
source = {{ kind = "cog", path = "{}" }}
ramp = "{}"

[[layer.op]]
kind = "geomorphon"
search_metres = 400.0
flatness_degrees = 1.0
"#,
        toml_path("ridges.tif"),
        toml_path("landforms.txt")
    );
    let pixels = relief_tile(&layer_file, "landforms").await;
    let colours: HashSet<[u8; 4]> = pixels.into_iter().filter(|pixel| pixel[3] != 0).collect();
    let [ridge, slope, valley] = [
        [200, 62, 48, 255],
        [250, 238, 170, 255],
        [66, 122, 190, 255],
    ];
    assert_eq!(colours, HashSet::from([ridge, slope, valley]));
}
