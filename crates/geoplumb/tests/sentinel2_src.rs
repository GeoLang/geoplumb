use std::fs;
use std::path::{Path, PathBuf};

use geoplumb::caps::{BandDtypes, Dtype, ValueKind};
use geoplumb::element::Source;
use geoplumb::elements::{
    Cast, RasterSrc, Sentinel2Band, Sentinel2Product, Sentinel2Src, write_jp2,
};
use geoplumb::export::ExportGrid;
use geoplumb::{Bbox, Crs, Engine, Graph, RasterChunk, WindowReq};
use terrano_core::{BandedRaster, Raster};

const ORIGIN_X: f64 = 399_960.0;
const ORIGIN_Y: f64 = 5_300_040.0;

fn copy_metadata(level: &str, product: &Path, edit: impl Fn(String) -> String) {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/sentinel2_fixture")
        .join(level);
    let granule = granule(level);
    for (name, to) in [
        (format!("MTD_MSI{level}.xml"), product.to_path_buf()),
        ("MTD_TL.xml".to_string(), product.join(&granule)),
    ] {
        fs::create_dir_all(to.join("IMG_DATA")).unwrap();
        let text = fs::read_to_string(fixture.join(&name)).unwrap();
        fs::write(to.join(&name), edit(text)).unwrap();
    }
}

fn granule(level: &str) -> String {
    format!("GRANULE/{level}_T32TMT_A050713_20261121T102751")
}

fn image_path(product: &Path, level: &str, band: Sentinel2Band) -> PathBuf {
    let images = product.join(granule(level)).join("IMG_DATA");
    let (name, metres) = (band.name(), band.resolution());
    match level {
        "L2A" => images.join(format!(
            "R{metres}m/T32TMT_20261121T102239_{name}_{metres}m.jp2"
        )),
        _ => images.join(format!("T32TMT_20261121T102239_{name}.jp2")),
    }
}

async fn write_image(
    product: &Path,
    level: &str,
    band: Sentinel2Band,
    count: impl Fn(usize, usize) -> u16,
) {
    let metres = band.resolution() as usize;
    let side = 2640 / metres;
    let counts = (0..side * side)
        .map(|index| f64::from(count(index % side, index / side)))
        .collect();
    let counts = Raster::from_vec(side, side, counts, metres as f64, f64::NAN).unwrap();
    let crs = Crs::from_epsg(32632).unwrap();
    let source = RasterSrc::new(
        BandedRaster::new(vec![counts]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        crs,
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(source));
    let dtype = match band {
        Sentinel2Band::Scl => Dtype::U8 { nodata: Some(255) },
        _ => Dtype::U16 {
            nodata: Some(65_535),
        },
    };
    let node = graph.add_transform(node, Box::new(Cast::new(BandDtypes::from(dtype))));
    let engine = Engine::new(graph, 1 << 24).unwrap();
    let grid = ExportGrid {
        origin_x: ORIGIN_X,
        origin_y: ORIGIN_Y,
        pixel_size: metres as f64,
        cols: side,
        rows: side,
    };
    let path = image_path(product, level, band);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    write_jp2(&engine, node, grid, None, &path).await.unwrap();
}

async fn pull(source: Sentinel2Src, resolution: f64) -> RasterChunk {
    let bbox = source.extent().unwrap();
    assert_eq!(
        bbox,
        Bbox::new(ORIGIN_X, ORIGIN_Y - 2640.0, ORIGIN_X + 2640.0, ORIGIN_Y)
    );
    let mut graph = Graph::new();
    let node = graph.add_source(Box::new(source));
    let engine = Engine::new(graph, 1 << 24).unwrap();
    let request = WindowReq {
        bbox,
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    chunk.into_raster().unwrap()
}

fn values(chunk: &RasterChunk, band: usize) -> Raster {
    chunk
        .bands
        .band(band)
        .unwrap()
        .to_raster()
        .unwrap()
        .into_owned()
}

fn cell(raster: &Raster, column: usize, row: usize) -> f64 {
    raster.data()[row * raster.width() + column]
}

fn assert_close(got: f64, expected: f64) {
    assert!((got - expected).abs() < 1e-6, "{got}, expected {expected}");
}

#[tokio::test]
async fn an_l2a_layer_joins_bands_of_three_resolutions_on_the_finest_grid() {
    let directory = tempfile::tempdir().unwrap();
    let product = directory.path();
    copy_metadata("L2A", product, |text| text);
    let scene_class = |column: usize, row: usize| match (column, row) {
        (0, 0) => 0,
        _ => 4 + (column % 2) as u16 * 7,
    };
    write_image(product, "L2A", Sentinel2Band::B04, |column, row| {
        match (column, row) {
            (0, _) => 0,
            (1, _) => 32_767,
            _ => 900 + column as u16,
        }
    })
    .await;
    write_image(product, "L2A", Sentinel2Band::Scl, scene_class).await;
    write_image(product, "L2A", Sentinel2Band::Aot, |_, _| 72).await;
    write_image(product, "L2A", Sentinel2Band::B01, |column, _| {
        1000 + column as u16 * 60
    })
    .await;

    let bands = [
        Sentinel2Band::Scl,
        Sentinel2Band::B04,
        Sentinel2Band::Aot,
        Sentinel2Band::B01,
    ];
    let chunk = pull(Sentinel2Src::open(product, &bands).unwrap(), 10.0).await;
    assert_eq!(chunk.crs, Crs::from_epsg(32632).unwrap());
    let dtypes: Vec<Dtype> = chunk.bands.bands().iter().map(Dtype::of).collect();
    let classes = Dtype::U8 { nodata: Some(0) };
    assert_eq!(dtypes, [classes, Dtype::F32, Dtype::F32, Dtype::F32]);

    let scl = values(&chunk, 0);
    assert_eq!((scl.width(), scl.height()), (264, 264));
    for (index, &code) in scl.data().iter().enumerate() {
        match scene_class(index % 264 / 2, index / 264 / 2) {
            0 => assert!(code.is_nan(), "class 0 is nodata, cell {index} is {code}"),
            class => assert_eq!(code, f64::from(class), "cell {index}"),
        }
    }

    let red = values(&chunk, 1);
    assert!(cell(&red, 0, 7).is_nan(), "count 0 is nodata");
    assert!(cell(&red, 1, 7).is_nan(), "the saturated count is nodata");
    assert_close(cell(&red, 50, 7), -0.005);
    assert_close(cell(&red, 200, 7), 0.01);
    assert_close(cell(&values(&chunk, 2), 100, 100), 0.072);

    // the coastal band rises 0.006 from one 60 m pixel to the next, so 0.001 per 10 m pixel
    let coastal = values(&chunk, 3);
    for column in 3..261 {
        assert_close(cell(&coastal, column, 100), (column as f64 - 2.5) * 0.001);
    }
}

#[tokio::test]
async fn a_zoomed_out_scl_has_the_most_frequent_class_and_not_a_wavelet_average() {
    let directory = tempfile::tempdir().unwrap();
    let product = directory.path();
    copy_metadata("L2A", product, |text| text);
    write_image(product, "L2A", Sentinel2Band::Scl, |column, row| {
        match (column % 2, row % 2) {
            (1, 1) => 11,
            _ => 4,
        }
    })
    .await;
    let source = Sentinel2Src::open(product, &[Sentinel2Band::Scl]).unwrap();
    let scl = values(&pull(source, 40.0).await, 0);
    assert_eq!((scl.width(), scl.height()), (66, 66));
    assert!(
        scl.data().iter().all(|&code| code == 4.0),
        "{:?}",
        &scl.data()[..8]
    );
}

#[tokio::test]
async fn l1c_offsets_are_those_of_the_band_and_absent_before_baseline_04_00() {
    let directory = tempfile::tempdir().unwrap();
    let after = directory.path().join("after");
    // band_id 8 is B8A, between B08 and B09
    copy_metadata("L1C", &after, |text| {
        text.replace("band_id=\"8\">-1000<", "band_id=\"8\">-500<")
    });
    let before = directory.path().join("before");
    copy_metadata("L1C", &before, |text| {
        let without_offsets = match text.split_once("<Radiometric_Offset_List>") {
            Some((head, rest)) => {
                let (_, tail) = rest.split_once("</Radiometric_Offset_List>").unwrap();
                format!("{head}{tail}")
            }
            None => text,
        };
        without_offsets.replace(">05.13<", ">03.01<")
    });
    for (product, expected) in [(&after, [0.2, 0.15]), (&before, [0.25, 0.25])] {
        let mut read = Vec::new();
        for band in [Sentinel2Band::B8a, Sentinel2Band::B09] {
            write_image(product, "L1C", band, |_, _| 2500).await;
            let source = Sentinel2Src::open(product, &[band]).unwrap();
            let chunk = pull(source, f64::from(band.resolution())).await;
            read.push(cell(&values(&chunk, 0), 5, 5));
        }
        assert_close(read[0], expected[0]);
        assert_close(read[1], expected[1]);
    }
}

#[tokio::test]
async fn products_that_cannot_be_read_right_are_refused_by_name() {
    let directory = tempfile::tempdir().unwrap();
    let error_of = |name: &str, level: &str, from: &str, to: &str| {
        let product = directory.path().join(name);
        copy_metadata(level, &product, |text| text.replace(from, to));
        Sentinel2Product::open(&product).unwrap_err().to_string()
    };
    for (index, (level, from, to, expected)) in [
        ("L1C", ">05.13<", ">99.99<", "PROCESSING_BASELINE \"99.99\""),
        (
            "L1C",
            "Radiometric_Offset_List",
            "Other",
            "has no Radiometric_Offset_List",
        ),
        (
            "L2A",
            "band_id=\"3\"",
            "band_id=\"33\"",
            "has no BOA_ADD_OFFSET with band_id 3",
        ),
        ("L2A", ">10000<", ">0<", "BOA_QUANTIFICATION_VALUE 0"),
        ("L1C", "<XDIM>20<", "<XDIM>21<", "in the grid of 20 m"),
        (
            "L1C",
            "<IMAGE_FILE>GRANULE/",
            "<IMAGE_FILE>../GRANULE/",
            "no plain path",
        ),
        ("L1C", "</n1:General_Info>", "", "MTD_MSIL1C.xml"),
    ]
    .into_iter()
    .enumerate()
    {
        let error = error_of(&index.to_string(), level, from, to);
        assert!(error.contains(expected), "{expected}: {error}");
    }

    let product = directory.path().join("images");
    copy_metadata("L2A", &product, |text| text);
    let refusal = |band| match Sentinel2Src::open(&product, &[band]) {
        Ok(_) => panic!("{band:?} opened"),
        Err(error) => error.to_string(),
    };
    let missing_band = refusal(Sentinel2Band::B10);
    assert!(
        missing_band.contains("lists no B10 image at 60 m"),
        "{missing_band}"
    );
    let missing_file = refusal(Sentinel2Band::B04);
    assert!(
        missing_file.contains("the product is cut short"),
        "{missing_file}"
    );

    write_image(&product, "L2A", Sentinel2Band::B04, |column, row| {
        (column * row) as u16
    })
    .await;
    let path = image_path(&product, "L2A", Sentinel2Band::B04);
    let whole = fs::read(&path).unwrap();
    fs::write(&path, &whole[..whole.len() / 2]).unwrap();
    let cut_image = refusal(Sentinel2Band::B04);
    assert!(cut_image.contains("B04_10m.jp2"), "{cut_image}");
    let coarser = image_path(&product, "L2A", Sentinel2Band::B05);
    fs::create_dir_all(coarser.parent().unwrap()).unwrap();
    fs::write(&coarser, &whole).unwrap();
    let other_size = refusal(Sentinel2Band::B05);
    assert!(
        other_size.contains("264 x 264 pixels, and the tile metadata has 132 x 132"),
        "{other_size}"
    );

    let empty = tempfile::tempdir().unwrap();
    let error = Sentinel2Product::open(empty.path())
        .unwrap_err()
        .to_string();
    assert!(
        error.contains("no MTD_MSIL1C.xml or MTD_MSIL2A.xml"),
        "{error}"
    );
}
