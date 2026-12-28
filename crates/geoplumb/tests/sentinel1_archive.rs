mod hosted_directory;

use std::collections::HashMap;
use std::path::{Path, PathBuf};

use axum::http::StatusCode;
use futures::executor::block_on;
use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::sensor_ortho::{SceneGrid, SceneProduct, SensorSceneOptions, SensorSource};
use geoplumb::elements::sentinel1::{
    Backscatter, Polarisation, ProductLocation, Sentinel1Bands, Sentinel1Scene,
};
use geoplumb::elements::{Mosaic, SasTokenService};
use geoplumb::resample::Kernel;
use geoplumb::window::WindowReq;
use geoplumb::{Bbox, Crs, Engine, Graph};
use hosted_directory::{HostedDirectory, host_directory};
use terrano_core::{CogParams, Compression, Raster, write_cog};

const ESA_NAME: &str = "s1a-iw-grd-vv-20251025t172340-20251025t172405-061585-07b12b-001";

struct Slice {
    columns: usize,
    rows: usize,
    first_line_time: &'static str,
    amplitudes: Vec<f64>,
}

fn image(slice: &Slice) -> Vec<u8> {
    let amplitudes = slice.amplitudes.clone();
    let raster = Raster::from_vec(slice.columns, slice.rows, amplitudes, 1.0, f64::NAN).unwrap();
    let parameters = CogParams {
        tile_width: 128,
        tile_height: 128,
        overview_levels: 2,
        pixel_width: 1.0,
        pixel_height: 1.0,
        compression: Compression::Deflate,
        ..CogParams::default()
    };
    let mut bytes = std::io::Cursor::new(Vec::new());
    write_cog(&raster, &parameters, &mut bytes).unwrap();
    bytes.into_inner()
}

fn product(slice: &Slice, archive_name: impl Fn(&str) -> String) -> HashMap<String, Vec<u8>> {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/sentinel1_fixture");
    let text = |name: &str| std::fs::read_to_string(fixture.join(name)).unwrap();
    let mut files = HashMap::new();
    let mut objects = String::new();
    for (folder, table) in [
        ("annotation", ""),
        ("annotation/calibration", "calibration-"),
        ("annotation/calibration", "noise-"),
    ] {
        let xml = text(&format!("{folder}/{table}iw-vv.xml"))
            .replace(">26270<", &format!(">{}<", slice.columns))
            .replace(">16682<", &format!(">{}<", slice.rows))
            .replace(
                "<productFirstLineUtcTime>2025-10-25T17:23:40.368618<",
                &format!("<productFirstLineUtcTime>{}<", slice.first_line_time),
            );
        let name = archive_name(&format!("{table}{ESA_NAME}.xml"));
        files.insert(format!("{folder}/{name}"), xml.into_bytes());
        objects += &format!(
            r#"<dataObject><byteStream><fileLocation href="./{folder}/{table}{ESA_NAME}.xml"/></byteStream></dataObject>"#
        );
    }
    let measurement = archive_name(&format!("{ESA_NAME}.tiff"));
    files.insert(format!("measurement/{measurement}"), image(slice));
    objects += &format!(
        r#"<dataObject><byteStream><fileLocation href="./measurement/{ESA_NAME}.tiff"/></byteStream></dataObject>"#
    );
    let manifest = text("manifest.safe").replace(
        "</ns0:XFDU>",
        &format!("<dataObjectSection>{objects}</dataObjectSection></ns0:XFDU>"),
    );
    files.insert("manifest.safe".into(), manifest.into_bytes());
    files
}

fn write_files(directory: &Path, files: &HashMap<String, Vec<u8>>) {
    for (name, bytes) in files {
        let path = directory.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, bytes).unwrap();
    }
}

fn hosted_under(folder: &str, files: HashMap<String, Vec<u8>>) -> HashMap<String, Vec<u8>> {
    files
        .into_iter()
        .map(|(name, bytes)| (format!("{folder}/{name}"), bytes))
        .collect()
}

fn open(location: ProductLocation, resolution: Option<f64>) -> geoplumb::Result<SensorSource> {
    let options = SensorSceneOptions {
        product: SceneProduct::Sentinel1(Sentinel1Scene {
            location,
            bands: Sentinel1Bands {
                polarisations: vec![Polarisation::Vv],
                backscatter: Backscatter::Sigma0,
                remove_noise: true,
            },
            orbit: None,
        }),
        value_kinds: ValueKind::Continuous.into(),
        nodata: None,
        continuous_kernel: Kernel::Bilinear,
        toa_reflectance: false,
        crs: Crs::from_epsg(32631).unwrap(),
        grid: resolution.map_or(SceneGrid::Suggested, SceneGrid::Resolution),
    };
    SensorSource::open(options, Some(700.0))
}

fn directory(path: &Path) -> ProductLocation {
    ProductLocation::Directory(PathBuf::from(path))
}

fn middle_window(source: &SensorSource) -> WindowReq {
    let extent = source.extent().unwrap();
    let resolution = source.grid().base_resolution;
    let x = (extent.min_x + extent.max_x) / 2.0;
    let y = (extent.min_y + extent.max_y) / 2.0;
    WindowReq {
        bbox: Bbox::new(x, y, x + 64.0 * resolution, y + 64.0 * resolution),
        resolution,
        time: None,
    }
}

fn middle_cells(source: &SensorSource) -> Vec<f64> {
    let chunk = block_on(source.read(&middle_window(source))).unwrap();
    let band = chunk.raster().unwrap().bands.band(0).unwrap();
    band.to_raster().unwrap().data().to_vec()
}

fn speckled_slice() -> Slice {
    let (columns, rows) = (1024, 1024);
    let mut state = 1u32;
    Slice {
        columns,
        rows,
        first_line_time: "2025-10-25T17:23:40.368618",
        amplitudes: (0..columns * rows)
            .map(|_| {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                f64::from(state >> 20) + 1.0
            })
            .collect(),
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_small_window_of_a_product_behind_a_url_requests_the_image_tiles_under_it() {
    let slice = speckled_slice();
    let on_disk = tempfile::tempdir().unwrap();
    write_files(on_disk.path(), &product(&slice, str::to_string));
    let expected = middle_cells(&open(directory(on_disk.path()), None).unwrap());
    assert!(expected.iter().all(|value| value.is_finite()));

    let archives: [fn(&str) -> String; 3] = [
        str::to_string,
        |name| {
            let (stem, extension) = name.rsplit_once('.').unwrap();
            format!("{stem}-cog.{extension}")
        },
        |name| name.replace(ESA_NAME, "iw-vv"),
    ];
    for archive_name in archives {
        let files = hosted_under("S1A.SAFE", product(&slice, archive_name));
        let image = format!(
            "S1A.SAFE/measurement/{}",
            archive_name(&format!("{ESA_NAME}.tiff"))
        );
        let image_bytes = files[&image].len();
        let hosted = HostedDirectory::new(files, false);
        let url = format!("{}/files/S1A.SAFE/", host_directory(hosted.clone()).await);
        let found = tokio::task::spawn_blocking(move || {
            let location = ProductLocation::Url {
                url,
                sas_token: None,
            };
            middle_cells(&open(location, None).unwrap())
        })
        .await
        .unwrap();
        assert_eq!(found, expected);
        let requested = hosted.sent_bytes.lock().unwrap()[&image];
        assert!(
            requested * 10 < image_bytes,
            "{requested} of the image's {image_bytes} bytes were requested"
        );
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_403_for_one_archives_file_names_does_not_stop_the_search_for_the_others() {
    let mut slice = speckled_slice();
    slice.columns = 64;
    slice.rows = 48;
    slice.amplitudes.truncate(64 * 48);
    let open_hosted = async |files| {
        let hosted = HostedDirectory::new(files, false);
        *hosted.missing_file_status.lock().unwrap() = StatusCode::FORBIDDEN;
        let url = format!("{}/files", host_directory(hosted).await);
        tokio::task::spawn_blocking(move || {
            let location = ProductLocation::Url {
                url,
                sas_token: None,
            };
            open(location, None).map(|_| ()).map_err(|e| e.to_string())
        })
        .await
        .unwrap()
    };
    let short_names = product(&slice, |name| name.replace(ESA_NAME, "iw-vv"));
    assert_eq!(open_hosted(short_names).await, Ok(()));

    let mut without_annotation = product(&slice, str::to_string);
    without_annotation.retain(|name, _| !name.starts_with("annotation/"));
    let error = open_hosted(without_annotation).await.unwrap_err();
    assert!(error.contains("403"), "{error}");
    assert!(error.contains("annotation/iw-vv.xml"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_image_replaced_after_its_product_was_opened_fails_the_read() {
    let files = product(&speckled_slice(), str::to_string);
    let hosted = HostedDirectory::new(files, false);
    let url = format!("{}/files", host_directory(hosted.clone()).await);
    let read = tokio::task::spawn_blocking(move || {
        let location = ProductLocation::Url {
            url,
            sas_token: None,
        };
        let source = open(location, None).unwrap();
        *hosted.etag.lock().unwrap() = "\"second\"";
        block_on(source.read(&middle_window(&source))).map(|_| ())
    });
    let error = read.await.unwrap().unwrap_err().to_string();
    assert!(error.contains("changed since it was opened"), "{error}");
}

#[test]
fn a_product_url_with_a_query_is_refused() {
    let location = ProductLocation::Url {
        url: "http://127.0.0.1/S1A.SAFE?sig=secret".to_string(),
        sas_token: None,
    };
    let error = open(location, None).err().unwrap().to_string();
    assert!(error.contains("takes no query"), "{error}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stac_item_opens_the_product_of_its_manifest_with_one_token() {
    let slice = speckled_slice();
    let on_disk = tempfile::tempdir().unwrap();
    write_files(on_disk.path(), &product(&slice, str::to_string));
    let expected = middle_cells(&open(directory(on_disk.path()), None).unwrap());

    let files = hosted_under("grd/S1A.SAFE", product(&slice, str::to_string));
    let hosted = HostedDirectory::new(files, true);
    let base = host_directory(hosted.clone()).await;
    let manifest = |href: String| {
        serde_json::json!({
            "assets": {
                "schema-product-vv": { "href": "annotation/rfi/rfi-iw-vv.xml" },
                "safe-manifest": { "href": href },
            }
        })
        .to_string()
        .into_bytes()
    };
    let mut item_files = hosted_under("items/S1A.SAFE", product(&slice, str::to_string));
    item_files.extend([
        (
            "items/absolute".to_string(),
            manifest(format!("{base}/files/grd/S1A.SAFE/manifest.safe")),
        ),
        (
            "items/relative".to_string(),
            manifest("./S1A.SAFE/manifest.safe".to_string()),
        ),
        (
            "items/without".to_string(),
            br#"{"assets": {"vv": {"href": "iw-vv.tiff"}}}"#.to_vec(),
        ),
    ]);
    let items = HostedDirectory::new(item_files, false);
    let items_url = format!("{}/files/items", host_directory(items).await);
    let open_item = |name: &str, token_path: Option<&str>| {
        let location = ProductLocation::StacItem {
            url: format!("{items_url}/{name}"),
            sas_token: token_path.map(|path| SasTokenService {
                url: format!("{base}{path}"),
                storage_host: base.trim_start_matches("http://").to_string(),
            }),
        };
        tokio::task::spawn_blocking(move || {
            open(location, None)
                .map(|source| middle_cells(&source))
                .map_err(|e| e.to_string())
        })
    };
    for (name, token_path, message) in [
        ("absolute", None, "request failed: status 409"),
        ("absolute", Some("/refused"), "may require an account"),
        ("without", Some("/token"), "ends in manifest.safe"),
        ("missing", Some("/token"), "items/missing: not found"),
    ] {
        let error = open_item(name, token_path).await.unwrap().unwrap_err();
        assert!(error.contains(message), "{error}");
    }

    let found = open_item("absolute", Some("/token")).await.unwrap();
    assert_eq!(found.unwrap(), expected);
    let issued = &hosted.issued_tokens;
    assert_eq!(issued.load(std::sync::atomic::Ordering::SeqCst), 1);

    let relative = open_item("relative", None).await.unwrap();
    assert_eq!(relative.unwrap(), expected);
}

#[test]
fn slices_of_one_pass_with_one_resolution_join_without_a_seam() {
    let (columns, rows) = (64, 48);
    // the second slice starts 48 lines of 1.49854 ms after the first
    let slices = [
        ("2025-10-25T17:23:40.368618", 1000.0),
        ("2025-10-25T17:23:40.440548", 500.0),
    ];
    let mut graph = Graph::new();
    let mut directories = Vec::new();
    let mut nodes = Vec::new();
    let mut grids = Vec::new();
    for (first_line_time, amplitude) in slices {
        let on_disk = tempfile::tempdir().unwrap();
        let slice = Slice {
            columns,
            rows,
            first_line_time,
            amplitudes: vec![amplitude; columns * rows],
        };
        write_files(on_disk.path(), &product(&slice, str::to_string));
        let source = open(directory(on_disk.path()), Some(10.0)).unwrap();
        grids.push(source.grid());
        nodes.push((source.extent().unwrap(), graph.add_source(Box::new(source))));
        directories.push(on_disk);
    }
    assert_eq!(grids[0].base_resolution, 10.0);
    assert_eq!(grids[0], grids[1]);
    for (extent, _) in &nodes {
        for edge in [extent.min_x, extent.min_y, extent.max_x, extent.max_y] {
            assert_eq!(edge % 10.0, 0.0);
        }
    }
    let [(first_extent, first), (second_extent, second)] = nodes[..] else {
        unreachable!()
    };
    let mosaic = graph.add_fanin(&[first, second], Box::new(Mosaic::default()));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let extent = first_extent.union(&second_extent);
    for resolution in [10.0, 40.0] {
        let pixels = |length: f64| (length / resolution).ceil() * resolution;
        let window = WindowReq {
            bbox: Bbox::new(
                extent.min_x,
                extent.max_y - pixels(extent.height()),
                extent.min_x + pixels(extent.width()),
                extent.max_y,
            ),
            resolution,
            time: None,
        };
        let cells = |node| {
            let chunk = block_on(engine.pull(node, window)).unwrap();
            let raster = chunk.raster().unwrap();
            let band = raster.bands.band(0).unwrap().to_raster().unwrap();
            (raster.width(), band.data().to_vec())
        };
        let (width, joined) = cells(mosaic);
        let (_, first_cells) = cells(first);
        let (_, second_cells) = cells(second);
        assert!(second_cells.iter().any(|value| value.is_finite()));
        for ((joined, first), second) in joined.iter().zip(&first_cells).zip(&second_cells) {
            let expected = if first.is_finite() { first } else { second };
            assert!(
                joined.is_nan() && expected.is_nan() || (joined - expected).abs() < 1e-6,
                "{joined}, and the slice has {expected}"
            );
        }
        for column in 0..width {
            let covered: Vec<bool> = joined[column..]
                .iter()
                .step_by(width)
                .map(|value| value.is_finite())
                .collect();
            let edges = covered.windows(2).filter(|pair| pair[0] != pair[1]);
            assert!(edges.count() <= 2, "column {column}: {covered:?}");
        }
    }
}
