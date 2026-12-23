use std::collections::HashMap;
use std::path::Path;
use std::process::{Command, Output};

use axum::Router;
use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use geoplumb::elements::{GpkgSrc, feature_tables, write_geopackage};
use geoplumb::{Bbox, Crs, Source, VectorFeature, WindowReq};
use geoplumb_server::ExportQuery;
use geoplumb_server::chips::{ChipLayersQuery, ChipsQuery, Sampling, write_chips};
use geoplumb_server::config::Config;
use geoplumb_server::{Layer, router};
use projicio_core::iso19111::Criterion;
use projicio_core::{Coord3d, Transform};
use terrano_core::{
    CogParams, CogReader, Compression, GeoKeyDirectory, RangeRead, Raster, SampleFormat, write_cog,
};
use topoi_core::Point;
use topoi_core::geojson::{FeatureGeometry, read_geojson};
use tower::ServiceExt;

const W: usize = 600;
const H: usize = 400;
const CELL: f64 = 0.001;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

fn dem_at(lon: f64, lat: f64) -> f64 {
    500.0 + 200.0 * (lon * 8.0).sin() * (lat * 8.0).cos()
}

const CODES: [f64; 4] = [10.0, 20.0, 30.0, 80.0];

// classes change every one to three cells, so resampling twice moves many pixels to a neighbour's code
fn class_at(col: usize, row: usize) -> f64 {
    CODES[(col / 3 + row / 2 + col % 2) % CODES.len()]
}

fn write_cog_of(dir: &Path, name: &str, value: impl Fn(usize, usize) -> f64) -> String {
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            data.push(value(col, row));
        }
    }
    let raster = Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap();
    let params = CogParams {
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
    };
    let path = dir.join(name);
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog(&raster, &params, &mut file).unwrap();
    // windows temp paths hold `\U`, a unicode escape in a basic toml string
    path.display().to_string().replace('\\', "/")
}

fn write_dem(dir: &Path) -> String {
    write_cog_of(dir, "dem.tif", |col, row| {
        let lon = ORIGIN_X + (col as f64 + 0.5) * CELL;
        let lat = ORIGIN_Y - (row as f64 + 0.5) * CELL;
        dem_at(lon, lat)
    })
}

fn app(dir: &Path, export_dir: Option<&Path>) -> Router {
    let text = format!(
        r#"
[[layer]]
name = "dem"
source = {{ kind = "cog", path = "{}" }}
gray = {{ min = 300.0, max = 700.0 }}

[[layer]]
name = "classes"
source = {{ kind = "cog", path = "{}", value_kind = "categorical" }}
"#,
        write_dem(dir),
        write_cog_of(dir, "classes.tif", class_at)
    );
    let config = Config::parse(&text).expect("the layer file must parse");
    let layers = Layer::build_all(config, 64 << 20, None, None).expect("the layers must build");
    router(layers, export_dir.map(Path::to_path_buf))
}

struct Answer {
    status: StatusCode,
    content_type: String,
    content_disposition: String,
    body: Vec<u8>,
}

async fn get(app: &Router, uri: &str) -> Answer {
    let response = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let header_text = |name: header::HeaderName| {
        response
            .headers()
            .get(name)
            .map(|value| value.to_str().unwrap().to_string())
            .unwrap_or_default()
    };
    let status = response.status();
    let content_type = header_text(header::CONTENT_TYPE);
    let content_disposition = header_text(header::CONTENT_DISPOSITION);
    let body = axum::body::to_bytes(response.into_body(), 64 << 20)
        .await
        .unwrap()
        .to_vec();
    Answer {
        status,
        content_type,
        content_disposition,
        body,
    }
}

// a 10 km by 6 km utm 32n window around 7.3 e 46.8 n, its corners on whole 100 m
fn utm_window() -> [f64; 4] {
    let to_utm = Transform::new("EPSG:4326", "EPSG:32632").unwrap();
    let Coord3d {
        x: easting,
        y: northing,
        ..
    } = to_utm.convert(Coord3d::new(7.3, 46.8, 0.0)).unwrap();
    let (easting, northing) = (
        (easting / 100.0).round() * 100.0,
        (northing / 100.0).round() * 100.0,
    );
    [
        easting - 5000.0,
        northing - 3000.0,
        easting + 5000.0,
        northing + 3000.0,
    ]
}

#[tokio::test(flavor = "multi_thread")]
async fn a_wgs84_layer_exports_onto_the_utm_grid_it_was_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some(dir.path()));
    let [min_x, min_y, max_x, max_y] = utm_window();
    let answer = get(
        &app,
        &format!("/export/dem?bbox={min_x},{min_y},{max_x},{max_y}&crs=EPSG:32632&resolution=100"),
    )
    .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(answer.content_type, "image/tiff");
    assert_eq!(
        answer.content_disposition,
        "attachment; filename=\"dem.tif\""
    );

    assert_holds_the_dem_on_the_100_m_utm_grid(&CogReader::open(answer.body.as_slice()).unwrap());
}

fn assert_holds_the_dem_on_the_100_m_utm_grid<R: RangeRead>(reader: &CogReader<R>) {
    let [min_x, _, _, max_y] = utm_window();
    let meta = reader.meta().unwrap();
    assert_eq!(meta.geo_keys.epsg(), Some(32632));
    assert_eq!((meta.origin_x, meta.origin_y), (min_x, max_y));
    assert_eq!((meta.pixel_width, meta.pixel_height), (100.0, 100.0));
    let base = &reader.levels()[0];
    assert_eq!((base.width, base.height), (100, 60));

    // every pixel center, taken back to lon/lat, has to hold the dem there
    let to_wgs84 = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let pixels = reader.read_window(0, 0, 0, 100, 60).unwrap();
    for row in 0..60 {
        for col in 0..100 {
            let x = min_x + (col as f64 + 0.5) * 100.0;
            let y = max_y - (row as f64 + 0.5) * 100.0;
            let Coord3d { x: lon, y: lat, .. } = to_wgs84.convert(Coord3d::new(x, y, 0.0)).unwrap();
            let got = pixels.get(row, col).unwrap();
            assert!(
                (got - dem_at(lon, lat)).abs() < 0.05,
                "pixel {col},{row} at {lon},{lat} holds {got}, the dem is {}",
                dem_at(lon, lat)
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_categorical_export_samples_the_source_once_at_each_pixel_center() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some(dir.path()));
    let [min_x, min_y, max_x, max_y] = utm_window();
    let answer = get(
        &app,
        &format!(
            "/export/classes?bbox={min_x},{min_y},{max_x},{max_y}&crs=EPSG:32632&resolution=50"
        ),
    )
    .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );
    let reader = CogReader::open(answer.body.as_slice()).unwrap();
    let (cols, rows) = (200, 120);
    assert_eq!(
        (reader.levels()[0].width, reader.levels()[0].height),
        (cols, rows)
    );
    let pixels = reader.read_window(0, 0, 0, cols, rows).unwrap();

    let to_wgs84 = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let mut mismatches = 0;
    for row in 0..rows {
        for col in 0..cols {
            let x = min_x + (col as f64 + 0.5) * 50.0;
            let y = max_y - (row as f64 + 0.5) * 50.0;
            let Coord3d { x: lon, y: lat, .. } = to_wgs84.convert(Coord3d::new(x, y, 0.0)).unwrap();
            let source_col = ((lon - ORIGIN_X) / CELL).floor() as usize;
            let source_row = ((ORIGIN_Y - lat) / CELL).floor() as usize;
            if pixels.get(row, col).unwrap() != class_at(source_col, source_row) {
                mismatches += 1;
            }
        }
    }
    // a center within rounding of a cell edge can land in either cell
    assert!(
        mismatches * 1000 < cols * rows,
        "{mismatches} of {} pixels hold another cell's class",
        cols * rows
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_sizes_its_grid_the_way_gdalwarp_sizes_te_and_tr() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some(dir.path()));
    let [min_x, min_y, max_x, max_y] = utm_window();
    // gdalwarp rounds the 10 km by 6 km window's pixel counts
    for (resolution, size) in [(104.0, (96, 58)), (30.0, (333, 200))] {
        let answer = get(
            &app,
            &format!(
                "/export/dem?bbox={min_x},{min_y},{max_x},{max_y}&crs=EPSG:32632&resolution={resolution}"
            ),
        )
        .await;
        assert_eq!(
            answer.status,
            StatusCode::OK,
            "{}",
            String::from_utf8_lossy(&answer.body)
        );
        let reader = CogReader::open(answer.body.as_slice()).unwrap();
        assert_eq!(
            (
                reader.meta().unwrap().origin_x,
                reader.meta().unwrap().origin_y
            ),
            (min_x, max_y)
        );
        let base = &reader.levels()[0];
        assert_eq!((base.width, base.height), size, "resolution {resolution}");
    }
}

fn query_text(text: &str) -> String {
    text.bytes()
        .map(|byte| match byte.is_ascii_alphanumeric() {
            true => char::from(byte).to_string(),
            false => format!("%{byte:02X}"),
        })
        .collect()
}

// gdal_create -a_srs "+proj=eqearth +datum=WGS84" writes no geokeys and this WKT to the .aux.xml, GDAL 3.13.3
const EQUAL_EARTH_WKT: &str = r#"PROJCRS["unknown",BASEGEOGCRS["unknown",DATUM["World Geodetic System 1984",ELLIPSOID["WGS 84",6378137,298.257223563,LENGTHUNIT["metre",1]],ID["EPSG",6326]],PRIMEM["Greenwich",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8901]]],CONVERSION["unknown",METHOD["Equal Earth",ID["EPSG",1078]],PARAMETER["Longitude of natural origin",0,ANGLEUNIT["degree",0.0174532925199433],ID["EPSG",8802]],PARAMETER["False easting",0,LENGTHUNIT["metre",1],ID["EPSG",8806]],PARAMETER["False northing",0,LENGTHUNIT["metre",1],ID["EPSG",8807]]],CS[Cartesian,2],AXIS["(E)",east,ORDER[1],LENGTHUNIT["metre",1,ID["EPSG",9001]]],AXIS["(N)",north,ORDER[2],LENGTHUNIT["metre",1,ID["EPSG",9001]]]]"#;

#[tokio::test(flavor = "multi_thread")]
async fn an_export_it_cannot_serve_is_refused_naming_the_problem() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some(dir.path()));
    let [min_x, min_y, max_x, max_y] = utm_window();
    let bbox = format!("{min_x},{min_y},{max_x},{max_y}");
    let cases = [
        (
            "/export/dem?bbox=1,2,3&crs=EPSG:32632&resolution=100".to_string(),
            "four numbers",
        ),
        (
            "/export/dem?bbox=a,b,c,d&crs=EPSG:32632&resolution=100".to_string(),
            "four numbers",
        ),
        (
            format!(
                "/export/dem?bbox={max_x},{min_y},{min_x},{max_y}&crs=EPSG:32632&resolution=100"
            ),
            "no area",
        ),
        (
            format!("/export/dem?bbox={bbox}&crs=32632&resolution=100"),
            "EPSG:<code>",
        ),
        (
            format!("/export/dem?bbox={bbox}&crs=EPSG:1&resolution=100"),
            "EPSG:1 is not in the registry",
        ),
        (
            format!("/export/dem?bbox={bbox}&crs=EPSG:3855&resolution=100"),
            "no horizontal crs",
        ),
        (
            format!("/export/dem?bbox={bbox}&crs=EPSG:5498&resolution=100"),
            "has a vertical part",
        ),
        (
            format!(
                "/export/dem?bbox={bbox}&crs={}&resolution=100",
                query_text("EPSG:32632+5773")
            ),
            "has a vertical part",
        ),
        (
            format!(
                "/export/dem?bbox={bbox}&crs={}&resolution=100",
                query_text(EQUAL_EARTH_WKT)
            ),
            ".aux.xml",
        ),
        (format!("/export/dem?bbox={bbox}&resolution=100"), "crs"),
        (
            format!("/export/dem?bbox={bbox}&crs=EPSG:32632&resolution=0"),
            "positive",
        ),
        (
            format!("/export/dem?bbox={bbox}&crs=EPSG:32632&resolution=-100"),
            "positive",
        ),
        (
            format!("/export/dem?bbox={bbox}&crs=EPSG:32632&resolution=0.01"),
            "value export cap",
        ),
        (
            format!("/export/dem?bbox={bbox}&crs=EPSG:32632&resolution=100&t=yesterday"),
            "bad t parameter",
        ),
    ];
    for (uri, problem) in cases {
        let answer = get(&app, &uri).await;
        let reason = String::from_utf8_lossy(&answer.body);
        assert_eq!(answer.status, StatusCode::BAD_REQUEST, "{uri}: {reason}");
        assert!(reason.contains(problem), "{uri} answered {reason:?}");
    }

    let answer = get(
        &app,
        &format!("/export/nowhere?bbox={bbox}&crs=EPSG:32632&resolution=100"),
    )
    .await;
    assert_eq!(answer.status, StatusCode::NOT_FOUND);
}

// a transverse mercator no epsg code matches, its origin in the middle of the dem
const CUSTOM_TM_WKT: &str = r#"PROJCS["Custom TM",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],PROJECTION["Transverse_Mercator"],PARAMETER["latitude_of_origin",46.8],PARAMETER["central_meridian",7.3],PARAMETER["scale_factor",1],PARAMETER["false_easting",50000],PARAMETER["false_northing",50000],UNIT["metre",1]]"#;

#[tokio::test(flavor = "multi_thread")]
async fn an_export_in_a_crs_without_a_code_writes_its_geokeys_and_the_dem() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some(dir.path()));
    let (min_x, min_y, max_x, max_y) = (45_000.0, 45_000.0, 55_000.0, 55_000.0);
    let answer = get(
        &app,
        &format!(
            "/export/dem?bbox={min_x},{min_y},{max_x},{max_y}&crs={}&resolution=100",
            query_text(CUSTOM_TM_WKT)
        ),
    )
    .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );

    let reader = CogReader::open(answer.body.as_slice()).unwrap();
    let meta = reader.meta().unwrap();
    assert_eq!(meta.geo_keys.epsg(), None);
    let asked = Crs::parse(CUSTOM_TM_WKT).unwrap();
    assert_eq!(asked.epsg(), None);
    let read = Crs::from_geo_keys(&meta.geo_keys).unwrap();
    assert_eq!(read.epsg(), None);
    let (asked, read) = (asked.projicio().unwrap(), read.projicio().unwrap());
    assert!(
        asked.is_equivalent_to(&read, Criterion::Equivalent),
        "{asked:?} read back as {read:?}"
    );
    assert_eq!((meta.origin_x, meta.origin_y), (min_x, max_y));
    let base = &reader.levels()[0];
    assert_eq!((base.width, base.height), (100, 100));

    let to_wgs84 = Transform::new(CUSTOM_TM_WKT, "EPSG:4326").unwrap();
    let pixels = reader.read_window(0, 0, 0, 100, 100).unwrap();
    for row in 0..100 {
        for col in 0..100 {
            let x = min_x + (col as f64 + 0.5) * 100.0;
            let y = max_y - (row as f64 + 0.5) * 100.0;
            let Coord3d { x: lon, y: lat, .. } = to_wgs84.convert(Coord3d::new(x, y, 0.0)).unwrap();
            let got = pixels.get(row, col).unwrap();
            assert!(
                (got - dem_at(lon, lat)).abs() < 0.05,
                "pixel {col},{row} at {lon},{lat} holds {got}, the dem is {}",
                dem_at(lon, lat)
            );
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_lowercase_epsg_authority_names_the_same_crs() {
    let dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some(dir.path()));
    let [min_x, min_y, max_x, max_y] = utm_window();
    let answer = get(
        &app,
        &format!("/export/dem?bbox={min_x},{min_y},{max_x},{max_y}&crs=epsg:32632&resolution=100"),
    )
    .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );
    assert_eq!(
        CogReader::open(answer.body.as_slice())
            .unwrap()
            .meta()
            .unwrap()
            .geo_keys
            .epsg(),
        Some(32632)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_writes_its_file_under_the_export_dir() {
    let dir = tempfile::tempdir().unwrap();
    let [min_x, min_y, max_x, max_y] = utm_window();
    let uri =
        format!("/export/dem?bbox={min_x},{min_y},{max_x},{max_y}&crs=EPSG:32632&resolution=100");

    let answer = get(&app(dir.path(), None), &uri).await;
    let reason = String::from_utf8_lossy(&answer.body);
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR, "{reason}");
    assert!(reason.contains("GEOPLUMB_EXPORT_DIR"), "{reason}");

    let export_dir = tempfile::tempdir().unwrap();
    let app = app(dir.path(), Some(export_dir.path()));
    std::fs::remove_dir_all(export_dir.path()).unwrap();
    let answer = get(&app, &uri).await;
    let reason = String::from_utf8_lossy(&answer.body);
    assert_eq!(answer.status, StatusCode::INTERNAL_SERVER_ERROR, "{reason}");
    assert!(reason.contains("no temp file for the export"), "{reason}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_export_of_a_clip_raster_layer_is_nodata_past_its_cutline() {
    let dir = tempfile::tempdir().unwrap();
    let (west, south, east, north) = (7.1302, 46.8202, 7.1698, 46.8798);
    let cutline = serde_json::json!({
        "type": "Polygon",
        "coordinates": [[[west, south], [east, south], [east, north], [west, north], [west, south]]],
    });
    let cutline_path = dir.path().join("cutline.geojson");
    std::fs::write(&cutline_path, cutline.to_string()).unwrap();
    let text = format!(
        r#"
[[layer]]
name = "cutline"
source = {{ kind = "geojson", path = "{}" }}

[[layer]]
name = "clipped"
source = {{ kind = "cog", path = "{}" }}
gray = {{ min = 300.0, max = 700.0 }}

[[layer.op]]
kind = "clip_raster"
cutline = "cutline"
"#,
        cutline_path.display().to_string().replace('\\', "/"),
        write_dem(dir.path()),
    );
    let config = Config::parse(&text).expect("the layer file must parse");
    let layers = Layer::build_all(config, 64 << 20, None, None).expect("the layers must build");
    let app = router(layers, Some(dir.path().to_path_buf()));

    let answer = get(
        &app,
        "/export/clipped?bbox=7.1,46.8,7.2,46.9&crs=EPSG:4326&resolution=0.001",
    )
    .await;
    assert_eq!(
        answer.status,
        StatusCode::OK,
        "{}",
        String::from_utf8_lossy(&answer.body)
    );
    let reader = CogReader::open(answer.body.as_slice()).unwrap();
    let pixels = reader.read_window(0, 0, 0, 100, 100).unwrap();
    // two cells clear of the cut, where the export's resampling reads no neighbour across it
    let margin = 0.002;
    let (mut kept, mut blanked) = (0, 0);
    for row in 0..100 {
        for col in 0..100 {
            let lon = 7.1 + (col as f64 + 0.5) * CELL;
            let lat = 46.9 - (row as f64 + 0.5) * CELL;
            let got = pixels.get(row, col).unwrap();
            let inside = west + margin < lon
                && lon < east - margin
                && south + margin < lat
                && lat < north - margin;
            let outside = lon < west - margin
                || lon > east + margin
                || lat < south - margin
                || lat > north + margin;
            if inside {
                kept += 1;
                assert!(
                    (got - dem_at(lon, lat)).abs() < 1e-6,
                    "pixel {col},{row} holds {got}"
                );
            } else if outside {
                blanked += 1;
                assert!(got.is_nan(), "pixel {col},{row} holds {got}");
            }
        }
    }
    assert!(kept > 0 && blanked > 0, "{kept} kept, {blanked} blanked");
}

fn geoplumb(arguments: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(arguments)
        .output()
        .unwrap()
}

fn stderr(output: &Output) -> String {
    String::from_utf8_lossy(&output.stderr).into_owned()
}

fn write_command_layers(dir: &Path) -> String {
    let sites = serde_json::json!({
        "type": "FeatureCollection",
        "features": [
            {
                "type": "Feature",
                "properties": { "name": "pier", "kind": "keep" },
                "geometry": { "type": "Point", "coordinates": [-122.45, 37.75] },
            },
            {
                "type": "Feature",
                "properties": { "name": "dropped", "kind": "drop" },
                "geometry": { "type": "Point", "coordinates": [-122.40, 37.80] },
            },
            {
                "type": "Feature",
                "properties": { "name": "outside", "kind": "keep" },
                "geometry": { "type": "Point", "coordinates": [-122.20, 37.75] },
            },
            {
                "type": "Feature",
                "properties": { "name": "park", "kind": "keep" },
                "geometry": {
                    "type": "Polygon",
                    "coordinates": [[
                        [-122.48, 37.72], [-122.42, 37.72], [-122.42, 37.78],
                        [-122.48, 37.78], [-122.48, 37.72],
                    ]],
                },
            },
            {
                "type": "Feature",
                "properties": { "name": "ferry", "kind": "keep" },
                "geometry": {
                    "type": "LineString",
                    "coordinates": [[-122.35, 37.85], [-122.25, 37.85]],
                },
            },
        ],
    });
    let sites_path = dir.join("sites.geojson");
    std::fs::write(&sites_path, sites.to_string()).unwrap();
    let text = format!(
        r#"
[[layer]]
name = "dem"
source = {{ kind = "cog", path = "{dem}" }}

[[layer]]
name = "contours"
source = {{ kind = "cog", path = "{dem}" }}

[[layer.op]]
kind = "contours"
interval = 50.0

[[layer]]
name = "sites"
source = {{ kind = "geojson", path = "{sites}" }}

[[layer.op]]
kind = "vec_filter"
where = "kind = 'keep'"
"#,
        dem = write_dem(dir),
        sites = sites_path.display().to_string().replace('\\', "/"),
    );
    let path = dir.join("layers.toml");
    std::fs::write(&path, text).unwrap();
    path.display().to_string()
}

#[test]
fn geoplumb_run_writes_a_raster_layer_as_a_cog_on_the_grid_it_was_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_command_layers(dir.path());
    let [min_x, min_y, max_x, max_y] = utm_window();
    let out = dir.path().join("dem-utm.tif");
    let output = geoplumb(&[
        "run",
        &layers,
        "dem",
        "--bbox",
        &format!("{min_x},{min_y},{max_x},{max_y}"),
        "--crs",
        "EPSG:32632",
        "--resolution",
        "100",
        "-o",
        out.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stderr(&output));
    let file = std::fs::File::open(&out).unwrap();
    assert_holds_the_dem_on_the_100_m_utm_grid(&CogReader::open(file).unwrap());
}

#[test]
fn geoplumb_run_writes_contour_lines_as_geojson_on_their_elevation() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_command_layers(dir.path());
    let out = dir.path().join("contours.geojson");
    let output = geoplumb(&[
        "run",
        &layers,
        "contours",
        "--bbox",
        "7.2,46.7,7.4,46.9",
        "--crs",
        "EPSG:4326",
        "--resolution",
        "0.001",
        "-o",
        out.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stderr(&output));

    let collection = read_geojson(&std::fs::read_to_string(&out).unwrap()).unwrap();
    // the dem runs from about 300 to 480 m over this window
    let mut elevations: Vec<f64> = Vec::new();
    for feature in &collection.features {
        let elevation = feature.properties["elevation"].as_f64().unwrap();
        assert_eq!(elevation % 50.0, 0.0, "elevation {elevation}");
        elevations.push(elevation);
        let lines = match feature.geometry.as_ref().unwrap() {
            FeatureGeometry::LineString(line) => vec![line.clone()],
            FeatureGeometry::MultiLineString(lines) => lines.linestrings().to_vec(),
            other => panic!("contour {elevation} is {other:?}"),
        };
        for coord in lines.iter().flat_map(|line| line.coords()) {
            assert!(
                (7.2 - 1e-9..=7.4 + 1e-9).contains(&coord.x)
                    && (46.7 - 1e-9..=46.9 + 1e-9).contains(&coord.y),
                "contour {elevation} has a vertex at {},{} outside the bbox",
                coord.x,
                coord.y
            );
            let dem = dem_at(coord.x, coord.y);
            assert!(
                (dem - elevation).abs() < 0.05,
                "contour {elevation} passes {},{} where the dem is {dem}",
                coord.x,
                coord.y
            );
        }
    }
    elevations.sort_by(f64::total_cmp);
    elevations.dedup();
    assert_eq!(elevations, [350.0, 400.0, 450.0]);
}

#[test]
fn geoplumb_run_writes_a_filtered_vector_layer_clipped_to_a_western_bbox() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_command_layers(dir.path());
    let out = dir.path().join("sites.geojson");
    let output = geoplumb(&[
        "run",
        &layers,
        "sites",
        "--bbox",
        "-122.5,37.7,-122.3,37.9",
        "--crs",
        "EPSG:4326",
        "--resolution",
        "0.001",
        "-o",
        out.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stderr(&output));

    let collection = read_geojson(&std::fs::read_to_string(&out).unwrap()).unwrap();
    let mut names: Vec<&str> = collection
        .features
        .iter()
        .map(|feature| feature.properties["name"].as_str().unwrap())
        .collect();
    names.sort_unstable();
    assert_eq!(names, ["ferry", "park", "pier"]);
    let geometry_of = |name: &str| {
        collection
            .features
            .iter()
            .find(|feature| feature.properties["name"] == name)
            .and_then(|feature| feature.geometry.clone())
            .unwrap()
    };

    let FeatureGeometry::Point(pier) = geometry_of("pier") else {
        panic!("the pier is no longer a point");
    };
    assert_eq!((pier.0.x, pier.0.y), (-122.45, 37.75));

    let park = match geometry_of("park") {
        FeatureGeometry::Polygon(polygon) => polygon,
        FeatureGeometry::MultiPolygon(multi) if multi.polygons().len() == 1 => {
            multi.polygons()[0].clone()
        }
        other => panic!("the park is {other:?}"),
    };
    let ring = park.exterior().coords();
    let west = ring
        .iter()
        .map(|coord| coord.x)
        .fold(f64::INFINITY, f64::min);
    let east = ring
        .iter()
        .map(|coord| coord.x)
        .fold(f64::NEG_INFINITY, f64::max);
    let south = ring
        .iter()
        .map(|coord| coord.y)
        .fold(f64::INFINITY, f64::min);
    let north = ring
        .iter()
        .map(|coord| coord.y)
        .fold(f64::NEG_INFINITY, f64::max);
    for (got, want) in [
        (west, -122.48),
        (east, -122.42),
        (south, 37.72),
        (north, 37.78),
    ] {
        assert!(
            (got - want).abs() < 1e-6,
            "park edge {got}, the source has {want}"
        );
    }

    // the ferry line runs east past the bbox and is cut at its east edge
    let ferry = match geometry_of("ferry") {
        FeatureGeometry::LineString(line) => line.coords().to_vec(),
        FeatureGeometry::MultiLineString(lines) => lines
            .linestrings()
            .iter()
            .flat_map(|line| line.coords().to_vec())
            .collect(),
        other => panic!("the ferry is {other:?}"),
    };
    let east_end = ferry
        .iter()
        .map(|coord| coord.x)
        .fold(f64::NEG_INFINITY, f64::max);
    let west_end = ferry
        .iter()
        .map(|coord| coord.x)
        .fold(f64::INFINITY, f64::min);
    assert!(
        (east_end - -122.3).abs() < 1e-6,
        "the ferry ends at {east_end}"
    );
    assert!(
        (west_end - -122.35).abs() < 1e-6,
        "the ferry starts at {west_end}"
    );
    assert!(ferry.iter().all(|coord| (coord.y - 37.85).abs() < 1e-6));
}

#[tokio::test(flavor = "multi_thread")]
async fn geoplumb_run_writes_a_vector_layer_as_a_geopackage_in_the_crs_it_was_asked_for() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_command_layers(dir.path());
    let to_utm = Transform::new("EPSG:4326", "EPSG:32610").unwrap();
    let Coord3d {
        x: easting,
        y: northing,
        ..
    } = to_utm.convert(Coord3d::new(-122.4, 37.8, 0.0)).unwrap();
    let (easting, northing) = (
        (easting / 100.0).round() * 100.0,
        (northing / 100.0).round() * 100.0,
    );
    // 12 km each way holds the pier and the park, cuts the ferry and leaves out the outside site
    let reach = 12_000.0;
    let bbox = Bbox::new(
        easting - reach,
        northing - reach,
        easting + reach,
        northing + reach,
    );
    let out = dir.path().join("sites.gpkg");
    let output = geoplumb(&[
        "run",
        &layers,
        "sites",
        "--bbox",
        &format!(
            "{},{},{},{}",
            bbox.min_x, bbox.min_y, bbox.max_x, bbox.max_y
        ),
        "--crs",
        "EPSG:32610",
        "--resolution",
        "100",
        "-o",
        out.to_str().unwrap(),
    ]);
    assert!(output.status.success(), "{}", stderr(&output));

    let src = GpkgSrc::open(&out, Some("sites"), None).unwrap();
    let request = WindowReq {
        bbox,
        resolution: src.grid().base_resolution,
        time: None,
    };
    let chunk = src.read(&request).await.unwrap().into_vector().unwrap();
    assert_eq!(chunk.crs, Crs::from_epsg(32610).unwrap());
    let name_of = |feature: &geoplumb::VectorFeature| {
        feature.properties["name"].as_str().unwrap().to_string()
    };
    let mut names: Vec<String> = chunk.features.iter().map(name_of).collect();
    names.sort_unstable();
    assert_eq!(names, ["ferry", "park", "pier"]);

    let geometry_of = |name: &str| {
        chunk
            .features
            .iter()
            .find(|feature| name_of(feature) == name)
            .map(|feature| feature.geometry.clone())
            .unwrap()
    };
    let FeatureGeometry::Point(pier) = geometry_of("pier") else {
        panic!("the pier is no longer a point");
    };
    let Coord3d {
        x: pier_easting,
        y: pier_northing,
        ..
    } = to_utm.convert(Coord3d::new(-122.45, 37.75, 0.0)).unwrap();
    assert!(
        (pier.0.x - pier_easting).abs() < 0.01 && (pier.0.y - pier_northing).abs() < 0.01,
        "the pier is at {},{}, utm 10n puts it at {pier_easting},{pier_northing}",
        pier.0.x,
        pier.0.y
    );
    let ferry = match geometry_of("ferry") {
        FeatureGeometry::LineString(line) => line.coords().to_vec(),
        FeatureGeometry::MultiLineString(lines) => lines
            .linestrings()
            .iter()
            .flat_map(|line| line.coords().to_vec())
            .collect(),
        other => panic!("the ferry is {other:?}"),
    };
    let ferry_east_end = ferry
        .iter()
        .map(|coord| coord.x)
        .fold(f64::NEG_INFINITY, f64::max);
    assert!(
        (ferry_east_end - bbox.max_x).abs() < 1e-6,
        "the ferry ends at {ferry_east_end}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn geoplumb_run_into_an_existing_geopackage_replaces_its_layer_and_keeps_the_others() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_command_layers(dir.path());
    let out = dir.path().join("bay.gpkg");
    let buoy = |id: u64, lon: f64, name: &str| VectorFeature {
        id,
        geometry: FeatureGeometry::Point(Point::new(lon, 37.6)),
        properties: HashMap::from([("name".to_string(), serde_json::json!(name))]),
    };
    write_geopackage(
        &out,
        "buoys",
        &[buoy(0, -122.5, "outer"), buoy(1, -122.4, "inner")],
        &Crs::wgs84(),
    )
    .unwrap();

    // the second run replaces the sites table the first run wrote
    for _ in 0..2 {
        let output = geoplumb(&[
            "run",
            &layers,
            "sites",
            "--bbox",
            "-122.5,37.7,-122.3,37.9",
            "--crs",
            "EPSG:4326",
            "--resolution",
            "0.001",
            "-o",
            out.to_str().unwrap(),
        ]);
        assert!(output.status.success(), "{}", stderr(&output));
    }

    for (table, expected) in [
        ("buoys", vec!["inner", "outer"]),
        ("sites", vec!["ferry", "park", "pier"]),
    ] {
        let src = GpkgSrc::open(&out, Some(table), None).unwrap();
        let request = WindowReq {
            bbox: Bbox::new(-123.0, 37.0, -122.0, 38.0),
            resolution: src.grid().base_resolution,
            time: None,
        };
        let chunk = src.read(&request).await.unwrap().into_vector().unwrap();
        let mut names: Vec<&str> = chunk
            .features
            .iter()
            .map(|feature| feature.properties["name"].as_str().unwrap())
            .collect();
        names.sort_unstable();
        assert_eq!(names, expected, "{table}");
    }
}

#[test]
fn geoplumb_run_refuses_a_job_it_cannot_write_and_writes_no_file() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_command_layers(dir.path());
    let [min_x, min_y, max_x, max_y] = utm_window();
    let utm_bbox = format!("{min_x},{min_y},{max_x},{max_y}");
    let lon_lat_bbox = "7.2,46.7,7.4,46.9";
    let missing = dir.path().join("missing.toml").display().to_string();
    let cases: [(&str, &str, &str, &str, &str, &str); 11] = [
        (
            &layers,
            "dem",
            &utm_bbox,
            "EPSG:32632",
            "dem.gpkg",
            "raster layer, its output is a .tif",
        ),
        (
            &layers,
            "dem",
            &utm_bbox,
            "EPSG:32632+5773",
            "dem.tif",
            "has a vertical part",
        ),
        (
            &layers,
            "dem",
            &utm_bbox,
            "EPSG:3855",
            "dem.tif",
            "no horizontal crs",
        ),
        (
            &layers,
            "nowhere",
            &utm_bbox,
            "EPSG:32632",
            "dem.tif",
            "no layer is named nowhere, the file names dem, contours, sites",
        ),
        (
            &layers,
            "dem",
            lon_lat_bbox,
            "EPSG:4326",
            "dem.geojson",
            "raster layer, its output is a .tif",
        ),
        (
            &layers,
            "contours",
            lon_lat_bbox,
            "EPSG:4326",
            "contours.tif",
            "vector layer, its output is a .geojson",
        ),
        (
            &layers,
            "contours",
            &utm_bbox,
            "+proj=tmerc +lon_0=9 +x_0=500000 +ellps=GRS80 +units=m",
            "contours.geojson",
            "has no EPSG code",
        ),
        (
            &layers,
            "dem",
            "1,2,3",
            "EPSG:32632",
            "dem.tif",
            "four numbers",
        ),
        (&layers, "dem", &utm_bbox, "32632", "dem.tif", "EPSG:<code>"),
        (
            &layers,
            "dem",
            &utm_bbox,
            "EPSG:32632",
            "dem.tiff.txt",
            ".webp for a raster layer",
        ),
        (
            &missing,
            "dem",
            &utm_bbox,
            "EPSG:32632",
            "dem.tif",
            "missing.toml",
        ),
    ];
    let out_dir = dir.path().join("out");
    std::fs::create_dir(&out_dir).unwrap();
    for (layer_file, layer, bbox, crs, name, problem) in cases {
        let out = out_dir.join(name);
        let output = geoplumb(&[
            "run",
            layer_file,
            layer,
            "--bbox",
            bbox,
            "--crs",
            crs,
            "--resolution",
            "100",
            "-o",
            out.to_str().unwrap(),
        ]);
        let message = stderr(&output);
        assert_eq!(
            output.status.code(),
            Some(1),
            "{layer} to {name}: {message}"
        );
        assert!(message.contains(problem), "{layer} to {name}: {message}");
        assert!(!out.exists(), "{layer} to {name} left a file behind");
    }

    let output = geoplumb(&[
        "run",
        &layers,
        "dem",
        "--bbox",
        &utm_bbox,
        "--crs",
        "EPSG:32632",
        "--resolution",
        "100",
        "--t",
        "yesterday",
        "-o",
        out_dir.join("dem.tif").to_str().unwrap(),
    ]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("bad t parameter"),
        "{}",
        stderr(&output)
    );
    assert!(!out_dir.join("dem.tif").exists());

    let output = geoplumb(&["info", &layers]);
    assert_eq!(output.status.code(), Some(1));
    assert!(
        stderr(&output).contains("not a tiff"),
        "{}",
        stderr(&output)
    );
}

const FIELD_SIDE: usize = 100;

fn is_bare_field(col: usize, row: usize) -> bool {
    (col / FIELD_SIDE + row / FIELD_SIDE).is_multiple_of(2)
}

fn field_at(col: usize, row: usize) -> f64 {
    if is_bare_field(col, row) {
        return 40.0;
    }
    100.0 + 4.0 * ((col + row) % 2) as f64
}

#[test]
fn geoplumb_segment_writes_a_classified_polygon_per_field() {
    let dir = tempfile::tempdir().unwrap();
    let centre_of = |field_col: usize, field_row: usize| {
        let cell = |field: usize| (field * FIELD_SIDE + FIELD_SIDE / 2) as f64 + 0.5;
        [
            ORIGIN_X + cell(field_col) * CELL,
            ORIGIN_Y - cell(field_row) * CELL,
        ]
    };
    let training: Vec<_> = (0..W / FIELD_SIDE)
        .map(|field_col| {
            serde_json::json!({
                "type": "Feature",
                "properties": { "class": if field_col % 2 == 0 { 1 } else { 2 } },
                "geometry": { "type": "Point", "coordinates": centre_of(field_col, 0) },
            })
        })
        .collect();
    let training = serde_json::json!({ "type": "FeatureCollection", "features": training });
    let training_path = dir.path().join("training.geojson");
    std::fs::write(&training_path, training.to_string()).unwrap();
    let layers = dir.path().join("layers.toml");
    let text = format!(
        r#"
[[layer]]
name = "fields"
source = {{ kind = "cog", path = "{fields}" }}

[[layer]]
name = "training"
source = {{ kind = "geojson", path = "{training}" }}
"#,
        fields = write_cog_of(dir.path(), "fields.tif", field_at),
        training = training_path.display().to_string().replace('\\', "/"),
    );
    std::fs::write(&layers, text).unwrap();
    let output = dir.path().join("segments.geojson");
    let ran = geoplumb(&[
        "segment",
        layers.to_str().unwrap(),
        "fields",
        "--radius",
        "2",
        "--labels",
        "training",
        "--property",
        "class",
        "-o",
        output.to_str().unwrap(),
    ]);
    assert!(ran.status.success(), "{}", stderr(&ran));
    let collection = read_geojson(&std::fs::read_to_string(&output).unwrap()).unwrap();
    assert_eq!(
        collection.features.len(),
        (W / FIELD_SIDE) * (H / FIELD_SIDE)
    );
    for feature in &collection.features {
        let Some(FeatureGeometry::Polygon(polygon)) = &feature.geometry else {
            panic!("{:?}", feature.geometry);
        };
        let corners = polygon.exterior().coords();
        let west = corners
            .iter()
            .map(|corner| corner.x)
            .fold(f64::MAX, f64::min);
        let north = corners
            .iter()
            .map(|corner| corner.y)
            .fold(f64::MIN, f64::max);
        let col = ((west - ORIGIN_X) / CELL).round() as usize;
        let row = ((ORIGIN_Y - north) / CELL).round() as usize;
        let number = |name: &str| feature.properties[name].as_f64().unwrap();
        let (mean, class) = if is_bare_field(col, row) {
            (40.0, 1.0)
        } else {
            (102.0, 2.0)
        };
        assert_eq!(number("pixels"), (FIELD_SIDE * FIELD_SIDE) as f64);
        assert!((number("mean_b1") - mean).abs() < 1e-9);
        assert_eq!(number("class"), class, "field at {col},{row}");
        let area = polygon.exterior().area() / (CELL * CELL);
        assert!(
            (area - number("pixels")).abs() < 1e-3,
            "{area} pixels of area"
        );
    }
}

#[test]
fn geoplumb_info_prints_what_the_cog_declares() {
    let dir = tempfile::tempdir().unwrap();
    let raster = Raster::from_vec(W, H, vec![500.0; W * H], 20.0, f64::NAN).unwrap();
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 2,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 380000.0,
        origin_y: 5190000.0,
        pixel_width: 20.0,
        pixel_height: 20.0,
        compression: Compression::Deflate,
        format: SampleFormat::U16,
        nodata: Some(0.0.into()),
        palette: None,
        ..CogParams::default()
    };
    let path = dir.path().join("dem-u16.tif");
    write_cog(&raster, &params, &mut std::fs::File::create(&path).unwrap()).unwrap();

    let output = geoplumb(&["info", path.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    assert_eq!(
        String::from_utf8_lossy(&output.stdout),
        "size: 600 x 400\n\
         bands: 1\n\
         sample format: u16\n\
         bits: 16\n\
         crs: EPSG:32632\n\
         geotransform: 380000, 20, 0, 5190000, 0, -20\n\
         compression: deflate\n\
         predictor: none\n\
         nodata: 0\n\
         overviews:\n\
         - 300 x 200\n\
         - 150 x 100\n"
    );
}

#[test]
fn geoplumb_info_lists_an_unreadable_geodatabase_layer_with_its_error() {
    let dir = tempfile::tempdir().unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/filegdb_fixture/fixture.gdb");
    let geodatabase = dir.path().join("fixture.gdb");
    std::fs::create_dir(&geodatabase).unwrap();
    for entry in std::fs::read_dir(&fixture).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), geodatabase.join(entry.file_name())).unwrap();
    }
    std::fs::write(geodatabase.join("a0000000a.gdbtable.cdf"), b"").unwrap();

    let output = geoplumb(&["info", geodatabase.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert!(
        stdout.starts_with("layer: parcels\ngeometry: MultiPolygon\nfeatures: 3\n"),
        "{stdout}"
    );
    assert!(
        stdout.contains("\nlayer: roads\nerror: ")
            && stdout.ends_with("which gdal's OpenFileGDB driver does not read either\n"),
        "{stdout}"
    );
}

#[test]
fn geoplumb_info_lists_each_gml_feature_type_and_an_unreadable_one_with_its_error() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("mixed.gml");
    std::fs::write(
        &path,
        r#"<?xml version="1.0"?>
<ogr:FeatureCollection xmlns:ogr="http://ogr.maptools.org/" xmlns:gml="http://www.opengis.net/gml">
<gml:featureMember><ogr:site><ogr:g><gml:Point srsName="EPSG:32632"><gml:coordinates>1,2</gml:coordinates></gml:Point></ogr:g><ogr:n>4</ogr:n></ogr:site></gml:featureMember>
<gml:featureMember><ogr:arc><ogr:g><gml:Curve><gml:segments><gml:Arc><gml:posList>0 0 1 1 2 0</gml:posList></gml:Arc></gml:segments></gml:Curve></ogr:g></ogr:arc></gml:featureMember>
</ogr:FeatureCollection>"#,
    )
    .unwrap();
    let output = geoplumb(&["info", path.to_str().unwrap()]);
    assert!(output.status.success(), "{}", stderr(&output));
    let stdout = String::from_utf8_lossy(&output.stdout);
    assert_eq!(
        stdout.split("\n\n").next().unwrap(),
        "layer: site\ngeometry: Point\nfeatures: 1\nextent: 1, 2, 1, 2\ncrs: EPSG:32632\nfields:\n- n: Integer"
    );
    assert!(
        stdout.contains("\nlayer: arc\nerror: ") && stdout.contains("arcs are not read"),
        "{stdout}"
    );
}

const CHIP_PX: usize = 100;

fn chips_layer_file(dir: &Path, class_2_from: f64) -> std::path::PathBuf {
    let dem = write_dem(dir);
    let text = format!(
        r#"
[[layer]]
name = "dem"
source = {{ kind = "cog", path = "{dem}" }}

[[layer]]
name = "classes"
source = {{ kind = "cog", path = "{dem}" }}
gray = {{ min = 0.0, max = 3.0 }}

[[layer.op]]
kind = "reclassify"
classes = [
    {{ min = 0.0, max = {class_2_from:?}, value = 1.0 }},
    {{ min = {class_2_from:?}, max = 1000.0, value = 2.0 }},
]
"#
    );
    let path = dir.join("layers.toml");
    std::fs::write(&path, text).unwrap();
    path
}

fn chips_query(sampling: Sampling, seed: u64, validation: f64, block: usize) -> ChipsQuery {
    ChipsQuery {
        layers: ChipLayersQuery {
            image: "dem".into(),
            label: "classes".into(),
            window: ExportQuery {
                bbox: format!("{ORIGIN_X},46.6,7.6,{ORIGIN_Y}"),
                crs: "EPSG:4326".into(),
                resolution: CELL,
                t: None,
                resampling: None,
            },
            size: CHIP_PX,
        },
        sampling,
        seed,
        validation,
        block,
    }
}

fn chip_index(output: &Path) -> Vec<serde_json::Value> {
    std::fs::read_to_string(output.join("chips.jsonl"))
        .unwrap()
        .lines()
        .map(|line| serde_json::from_str(line).unwrap())
        .collect()
}

fn chip_cell(chip: &serde_json::Value) -> (usize, usize) {
    let id = chip["id"].as_str().unwrap();
    let (col, row) = id.split_once('_').unwrap();
    (col.parse().unwrap(), row.parse().unwrap())
}

fn chip_pixels(output: &Path, chip: &serde_json::Value, kind: &str) -> Raster {
    let path = output
        .join(chip["split"].as_str().unwrap())
        .join(kind)
        .join(format!("{}.tif", chip["id"].as_str().unwrap()));
    let bytes = std::fs::read(path).unwrap();
    let reader = CogReader::open(bytes.as_slice()).unwrap();
    reader.read_window(0, 0, 0, CHIP_PX, CHIP_PX).unwrap()
}

#[tokio::test]
async fn chips_cover_the_window_on_its_grid_and_keep_each_block_in_one_split() {
    let dir = tempfile::tempdir().unwrap();
    let layers = chips_layer_file(dir.path(), 500.0);
    let output = dir.path().join("chips");
    let written = write_chips(&layers, chips_query(Sampling::Grid, 3, 0.5, 2), &output)
        .await
        .unwrap();
    assert_eq!(written.train + written.validation, 24);
    assert!(written.train > 0 && written.validation > 0);

    let index = chip_index(&output);
    assert_eq!(index.len(), 24);
    let mut block_splits: HashMap<(usize, usize), String> = HashMap::new();
    for chip in &index {
        let (col, row) = chip_cell(chip);
        let split = chip["split"].as_str().unwrap().to_string();
        let earlier = block_splits
            .entry((col / 2, row / 2))
            .or_insert(split.clone());
        assert_eq!(*earlier, split, "chip {col}_{row} left its block's split");

        let image = chip_pixels(&output, chip, "images");
        let labels = chip_pixels(&output, chip, "labels");
        for r in 0..CHIP_PX {
            for c in 0..CHIP_PX {
                let lon = ORIGIN_X + ((col * CHIP_PX + c) as f64 + 0.5) * CELL;
                let lat = ORIGIN_Y - ((row * CHIP_PX + r) as f64 + 0.5) * CELL;
                let height = dem_at(lon, lat);
                assert!((image.get(r, c).unwrap() - height).abs() < 1e-9);
                let class = if height < 500.0 { 1.0 } else { 2.0 };
                assert_eq!(labels.get(r, c).unwrap(), class);
            }
        }
    }
}

#[tokio::test]
async fn chip_stats_are_the_mean_and_deviation_of_the_training_images() {
    let dir = tempfile::tempdir().unwrap();
    let layers = chips_layer_file(dir.path(), 500.0);
    let output = dir.path().join("chips");
    write_chips(&layers, chips_query(Sampling::Grid, 5, 0.3, 1), &output)
        .await
        .unwrap();

    let mut values = Vec::new();
    for chip in chip_index(&output) {
        if chip["split"] == "train" {
            values.extend_from_slice(chip_pixels(&output, &chip, "images").data());
        }
    }
    let mean = values.iter().sum::<f64>() / values.len() as f64;
    let variance = values.iter().map(|v| (v - mean).powi(2)).sum::<f64>() / values.len() as f64;
    let stats: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(output.join("stats.json")).unwrap()).unwrap();
    assert!((stats["mean"][0].as_f64().unwrap() - mean).abs() < 1e-6);
    assert!((stats["std"][0].as_f64().unwrap() - variance.sqrt()).abs() < 1e-6);
    let class_total: u64 = stats["class_pixels"]
        .as_object()
        .unwrap()
        .values()
        .map(|count| count.as_u64().unwrap())
        .sum();
    assert_eq!(class_total, values.len() as u64);
}

#[tokio::test]
async fn random_chips_take_the_count_and_repeat_with_their_seed() {
    let dir = tempfile::tempdir().unwrap();
    let layers = chips_layer_file(dir.path(), 500.0);
    let mut chosen = Vec::new();
    for (run, seed) in [(0, 1), (1, 1), (2, 2)] {
        let output = dir.path().join(format!("chips-{run}"));
        write_chips(
            &layers,
            chips_query(Sampling::Random { count: 5 }, seed, 0.0, 1),
            &output,
        )
        .await
        .unwrap();
        let mut cells: Vec<(usize, usize)> = chip_index(&output).iter().map(chip_cell).collect();
        cells.sort();
        assert_eq!(cells.len(), 5);
        chosen.push(cells);
    }
    assert_eq!(chosen[0], chosen[1]);
    assert_ne!(chosen[0], chosen[2]);
}

#[tokio::test]
async fn balanced_chips_take_the_cells_richest_in_the_rare_class() {
    let dir = tempfile::tempdir().unwrap();
    // heights from 600 m cover 6 percent of the window, in 7 of its 24 cells
    let layers = chips_layer_file(dir.path(), 600.0);
    let every_cell = dir.path().join("every-cell");
    write_chips(&layers, chips_query(Sampling::Grid, 1, 0.0, 1), &every_cell)
        .await
        .unwrap();
    let mut by_class_2 = chip_index(&every_cell);
    by_class_2
        .sort_by_key(|chip| std::cmp::Reverse(chip["class_pixels"]["2"].as_u64().unwrap_or(0)));
    let richest: Vec<(usize, usize)> = by_class_2[..3].iter().map(chip_cell).collect();

    let balanced = dir.path().join("balanced");
    let query = chips_query(Sampling::Balanced { count: 4 }, 1, 0.0, 1);
    let written = write_chips(&layers, query, &balanced).await.unwrap();
    assert_eq!(written.train, 4);
    let chosen: Vec<(usize, usize)> = chip_index(&balanced).iter().map(chip_cell).collect();
    for cell in richest {
        assert!(chosen.contains(&cell), "{cell:?} is not among {chosen:?}");
    }
}

#[tokio::test]
async fn chips_refuse_a_directory_that_holds_files() {
    let dir = tempfile::tempdir().unwrap();
    let layers = chips_layer_file(dir.path(), 500.0);
    let message = write_chips(&layers, chips_query(Sampling::Grid, 1, 0.2, 1), dir.path())
        .await
        .err()
        .unwrap();
    assert!(message.contains("not empty"), "{message}");
}

#[test]
fn geoplumb_info_prints_geodatabase_domains_relationships_and_measured_layers() {
    let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/filegdb_fixture");
    let items = geoplumb(&["info", fixtures.join("items.gdb").to_str().unwrap()]);
    assert!(items.status.success(), "{}", stderr(&items));
    let items = String::from_utf8_lossy(&items.stdout);
    for block in [
        "- small: Integer(Int16)\n  domain: small_codes\n",
        "domain: small_codes\n\
         description: small integers\n\
         type: coded\n\
         field type: Integer(Int16)\n\
         split policy: default value\n\
         merge policy: default value\n\
         values:\n\
         - -1: Unknown\n\
         - 0: None\n",
        "domain: height_range\n\
         description: height in metres\n\
         type: range\n\
         field type: Integer\n\
         split policy: default value\n\
         merge policy: default value\n\
         minimum: 0\n\
         maximum: 500\n",
        "relationship: parcel_surveys\n\
         type: association\n\
         related table type: features\n\
         cardinality: many to many\n\
         left table: parcels\n\
         right table: surveys\n\
         left fields: OBJECTID\n\
         right fields: OBJECTID\n\
         mapping table: parcel_surveys\n\
         left mapping fields: origin_fk\n\
         right mapping fields: destination_fk\n\
         backward label: surveyed parcels\n",
    ] {
        assert!(items.contains(block), "{block}\nnot in\n{items}");
    }

    let curves = geoplumb(&["info", fixtures.join("curves.gdb").to_str().unwrap()]);
    assert!(curves.status.success(), "{}", stderr(&curves));
    let curves = String::from_utf8_lossy(&curves.stdout);
    let measured = "layer: arcs_zm\n\
                    geometry: MultiLineStringZM\n\
                    features: 1\n";
    assert!(curves.contains(measured), "{curves}");
    assert!(
        curves.contains("coordinate resolution: xy 0.0001, z 0.0001, m 0.0001\n"),
        "{curves}"
    );
}

#[test]
fn geoplumb_convert_copies_each_geodatabase_layer_into_a_geopackage() {
    let dir = tempfile::tempdir().unwrap();
    let fixture =
        Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/filegdb_fixture/fixture.gdb");
    let output = dir.path().join("fixture.gpkg");
    let converted = geoplumb(&[
        "convert",
        fixture.to_str().unwrap(),
        "-o",
        output.to_str().unwrap(),
    ]);
    assert!(converted.status.success(), "{}", stderr(&converted));
    assert_eq!(
        String::from_utf8_lossy(&converted.stdout),
        "parcels: 3 features\nroads: 1 features\n"
    );
    assert_eq!(feature_tables(&output).unwrap(), ["parcels", "roads"]);
}

fn write_wide_cells(dir: &Path) -> String {
    let (columns, rows) = (40, 60);
    let values = (0..columns * rows).map(|cell| cell as f64).collect();
    let raster = Raster::from_vec(columns, rows, values, 1.0, f64::NAN).unwrap();
    let params = CogParams {
        overview_levels: 0,
        geo_keys: GeoKeyDirectory::geographic(4326),
        origin_x: 7.0,
        origin_y: 61.0,
        pixel_width: 0.002,
        pixel_height: 0.001,
        ..CogParams::default()
    };
    let path = dir.join("wide.tif");
    let mut file = std::fs::File::create(&path).unwrap();
    write_cog(&raster, &params, &mut file).unwrap();
    let path = path.display().to_string().replace('\\', "/");
    let layers = dir.join("wide.toml");
    std::fs::write(
        &layers,
        format!("[[layer]]\nname = \"wide\"\nsource = {{ kind = \"cog\", path = \"{path}\" }}\n"),
    )
    .unwrap();
    layers.display().to_string()
}

fn run_wide_cells(layers: &str, out: &Path, options: &[&str]) -> CogReader<std::fs::File> {
    let mut arguments = vec!["run", layers, "wide", "-o", out.to_str().unwrap()];
    arguments.extend(options);
    let output = geoplumb(&arguments);
    assert!(output.status.success(), "{}", stderr(&output));
    CogReader::open(std::fs::File::open(out).unwrap()).unwrap()
}

#[test]
fn geoplumb_run_copies_cells_wider_than_high_without_resampling() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_wide_cells(dir.path());
    let out = dir.path().join("out.tif");
    let cell = |column: usize, row: usize| (row * 40 + column) as f64;
    struct Copy {
        options: &'static [&'static str],
        origin: (f64, f64),
        size: (usize, usize),
        first_cell: (usize, usize),
    }
    let part = |options| Copy {
        options,
        origin: (7.02, 60.98),
        size: (5, 30),
        first_cell: (10, 20),
    };
    let copies = [
        Copy {
            options: &[],
            origin: (7.0, 61.0),
            size: (40, 60),
            first_cell: (0, 0),
        },
        part(&["--srcwin", "10,20,5,30"]),
        part(&["--bbox", "7.0201,60.9501,7.0299,60.9799"]),
    ];
    for Copy {
        options,
        origin,
        size,
        first_cell,
    } in copies
    {
        let reader = run_wide_cells(&layers, &out, options);
        let meta = reader.meta().unwrap();
        for (got, want) in [
            (meta.origin_x, origin.0),
            (meta.origin_y, origin.1),
            (meta.pixel_width, 0.002),
            (meta.pixel_height, 0.001),
        ] {
            assert!((got - want).abs() < 1e-12, "{options:?}: {got}, {want}");
        }
        let base = &reader.levels()[0];
        assert_eq!((base.width, base.height), size, "{options:?}");
        let read = reader.read_window(0, 0, 0, size.0, size.1).unwrap();
        for (index, value) in read.data().iter().enumerate() {
            let (column, row) = (index % size.0, index / size.0);
            assert_eq!(*value, cell(first_cell.0 + column, first_cell.1 + row));
        }
    }

    let halved = run_wide_cells(
        &layers,
        &out,
        &["--outsize", "50%,50%", "--resampling", "average"],
    );
    let meta = halved.meta().unwrap();
    assert!((meta.pixel_width - 0.004).abs() < 1e-12 && (meta.pixel_height - 0.002).abs() < 1e-12);
    let read = halved.read_window(0, 0, 0, 20, 30).unwrap();
    for (index, value) in read.data().iter().enumerate() {
        // four cells average to the corner they share
        let (column, row) = (2 * (index % 20), 2 * (index / 20));
        assert_eq!(
            *value,
            (cell(column, row) + cell(column + 1, row + 1)) / 2.0
        );
    }
}

#[test]
fn geoplumb_run_refuses_a_geotiff_of_rotated_cells_and_writes_them_to_a_png() {
    let dir = tempfile::tempdir().unwrap();
    let layers = write_wide_cells(dir.path());
    let rotated = "7, 0.002, -0.0001, 61, -0.0002, -0.001";
    std::fs::write(
        dir.path().join("wide.tif.aux.xml"),
        format!("<PAMDataset><GeoTransform>{rotated}</GeoTransform></PAMDataset>"),
    )
    .unwrap();
    let tif = dir.path().join("out.tif");
    let refused = geoplumb(&["run", &layers, "wide", "-o", tif.to_str().unwrap()]);
    assert!(!refused.status.success());
    assert!(stderr(&refused).contains("rotated"), "{}", stderr(&refused));
    assert!(!tif.exists());

    let png = dir.path().join("out.png");
    let written = geoplumb(&[
        "run",
        &layers,
        "wide",
        "--dtype",
        "u16",
        "-o",
        png.to_str().unwrap(),
    ]);
    assert!(written.status.success(), "{}", stderr(&written));
    let aux = std::fs::read_to_string(dir.path().join("out.png.aux.xml")).unwrap();
    assert!(
        aux.contains(&format!("<GeoTransform>{rotated}</GeoTransform>")),
        "{aux}"
    );
}
