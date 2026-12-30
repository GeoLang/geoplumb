use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{RasterOpLimits, RasterOpRequest, RasterOpRun, RasterOpSummary};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, DayAndLatitude, GeoKeyDirectory, Raster,
    SampleFormat, hargreaves_evapotranspiration, write_cog_bands,
};

const SIDE: usize = 40;

struct Placement {
    epsg: u16,
    origin: (f64, f64),
    cell_size: f64,
}

// uccle is on the line between the rows 19 and 20 of both
const DEGREES: Placement = Placement {
    epsg: 4326,
    origin: (4.3, 50.82),
    cell_size: 0.001,
};
const UTM_31: Placement = Placement {
    epsg: 32631,
    origin: (595_000.0, 5_628_600.0),
    cell_size: 30.0,
};

// each band has one value, and the first cell has none
fn opened(directory: &Path, placement: &Placement, values: &[f64]) -> Arc<dyn Source> {
    let path = directory.join("bands.tif");
    let bands = values.iter().map(|value| {
        let mut cells = vec![*value; SIDE * SIDE];
        cells[0] = f64::NAN;
        Raster::from_vec(SIDE, SIDE, cells, placement.cell_size, f64::NAN).unwrap()
    });
    let bands = BandedRaster::new(bands.collect()).unwrap();
    let params = CogParams {
        geo_keys: match placement.epsg {
            4326 => GeoKeyDirectory::geographic(4326),
            code => GeoKeyDirectory::projected(code),
        },
        origin_x: placement.origin.0,
        origin_y: placement.origin.1,
        pixel_width: placement.cell_size,
        pixel_height: placement.cell_size,
        compression: Compression::Deflate,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    write_cog_bands(&bands, &params, &mut std::fs::File::create(&path).unwrap()).unwrap();
    Arc::new(CogSrc::open_file(&path, ValueKind::Continuous, None).unwrap())
}

async fn run(source: Arc<dyn Source>, op: Value, output: &Path) -> Result<RasterOpSummary, String> {
    let request = RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    };
    let limits = RasterOpLimits {
        memory_bytes: 4 << 30,
        time: Duration::from_secs(600),
    };
    let run = RasterOpRun::open(source, &request, limits).map_err(|refusal| refusal.to_string())?;
    run.write(output).await
}

fn bands_in_row(path: &Path, row: usize) -> Vec<f64> {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let window = reader.read_window_bands(0, 0, 0, SIDE, SIDE).unwrap();
    let bands = window.bands().iter();
    bands
        .map(|band| {
            assert!(band.is_nodata(band.get(0, 0).unwrap()));
            band.get(row, SIDE / 2).unwrap()
        })
        .collect()
}

fn middle_of_bands(path: &Path) -> Vec<f64> {
    bands_in_row(path, SIDE / 2)
}

#[tokio::test]
async fn a_tasseled_cap_has_three_named_bands_of_the_six_in_the_image() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result.tif");
    let reflectance = [0.0, 0.0, 0.0, 0.5, 0.1, 0.0];
    let op = json!({ "kind": "tasseled_cap", "reflectance": "landsat_surface" });
    let image = opened(directory.path(), &UTM_31, &reflectance);
    let summary = run(image, op.clone(), &output).await.unwrap();
    let RasterOpSummary::Values {
        shown: Some(shown), ..
    } = summary
    else {
        panic!("{summary:?}");
    };
    assert_eq!(shown.band_names, ["Brightness", "Greenness", "Wetness"]);
    // 0.5 and 0.1 times the fourth and fifth weight of Zhai et al. 2022, Baig et al. 2014 and Shi and Xu 2019
    for (kind, expected) in [
        ("landsat_surface", [0.31404, 0.39722, 0.05197]),
        ("landsat_at_satellite", [0.33075, 0.37093, 0.09918]),
        ("sentinel2_at_satellite", [0.38376, 0.33252, -0.02256]),
    ] {
        let image = opened(directory.path(), &UTM_31, &reflectance);
        let op = json!({ "kind": "tasseled_cap", "reflectance": kind });
        run(image, op, &output).await.unwrap();
        for (value, expected) in middle_of_bands(&output).iter().zip(expected) {
            assert!(
                (value - expected).abs() < 1e-6,
                "{kind}: {value} {expected}"
            );
        }
    }

    let counts = opened(directory.path(), &UTM_31, &[9000.0; 6]);
    let refused = run(counts, op.clone(), &output).await.unwrap_err();
    assert!(refused.contains("0.0000275 * count"), "{refused}");

    let five_bands = opened(directory.path(), &UTM_31, &reflectance[..5]);
    let refused = run(five_bands, op, &output).await.unwrap_err();
    assert!(refused.contains("reads 6 bands"), "{refused}");
}

#[tokio::test]
async fn plants_use_the_water_of_the_worked_examples_in_degrees_and_in_metres() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result.tif");
    // example 18 of FAO 56, with the mean humidity that has its vapour pressure of 1.409 kPa
    let uccle = [21.5, 12.3, 70.53, 2.078, 22.07, 100.0];
    let every = json!({ "kind": "plant_water_use", "year": 2025, "month": 7, "day": 6 });
    let temperatures =
        json!({ "kind": "plant_water_from_temperatures", "year": 2025, "month": 7, "day": 6 });
    for placement in [&DEGREES, &UTM_31] {
        let weather = opened(directory.path(), placement, &uccle);
        run(weather, every.clone(), &output).await.unwrap();
        let millimetres = middle_of_bands(&output)[0];
        assert!((millimetres - 3.88).abs() < 0.02, "{millimetres}");

        // 0.0023 * (16.9 + 17.8) * sqrt(9.2) * 0.408 * 41.09
        let two_bands = opened(directory.path(), placement, &uccle[..2]);
        run(two_bands, temperatures.clone(), &output).await.unwrap();
        let millimetres = middle_of_bands(&output)[0];
        assert!((millimetres - 4.058).abs() < 0.01, "{millimetres}");
    }
}

#[tokio::test]
async fn each_cell_has_the_sun_of_its_latitude() {
    const NORTH_TO_SOUTH: Placement = Placement {
        epsg: 4326,
        origin: (4.0, 60.0),
        cell_size: 1.0,
    };
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result.tif");
    let temperatures = opened(directory.path(), &NORTH_TO_SOUTH, &[21.5, 12.3]);
    let in_december =
        json!({ "kind": "plant_water_from_temperatures", "year": 2025, "month": 12, "day": 21 });
    run(temperatures, in_december, &output).await.unwrap();
    for (row, latitude_degrees) in [(5, 54.5), (35, 24.5)] {
        let place = DayAndLatitude {
            day_of_year: 355,
            latitude_degrees,
        };
        let expected = hargreaves_evapotranspiration(21.5, 12.3, place);
        let millimetres = bands_in_row(&output, row)[0];
        assert!(
            (millimetres - expected).abs() < 1e-5,
            "{millimetres} {expected}"
        );
    }
}

#[tokio::test]
async fn weather_in_another_unit_or_order_is_refused() {
    let directory = tempfile::tempdir().unwrap();
    let output = directory.path().join("result.tif");
    let op = json!({ "kind": "plant_water_use", "month": 7, "day": 6 });
    for (bands, said) in [
        ([294.65, 285.45, 70.0, 2.0, 22.0, 100.0], "kelvin"),
        ([68.0, 50.0, 70.0, 2.0, 22.0, 100.0], "°F"),
        ([12.3, 21.5, 70.0, 2.0, 22.0, 100.0], "first band"),
        ([21.5, 12.3, 170.0, 2.0, 22.0, 100.0], "humidity"),
        ([21.5, 12.3, 0.7, 2.0, 22.0, 100.0], "humidity"),
        ([21.5, 12.3, 70.0, -2.0, 22.0, 100.0], "wind"),
        ([21.5, 12.3, 70.0, 2.0, 255.0, 100.0], "0.0864"),
        ([21.5, 12.3, 70.0, 2.0, 22.0, -9999.0], "nodata"),
    ] {
        let weather = opened(directory.path(), &DEGREES, &bands);
        let refused = run(weather, op.clone(), &output).await.unwrap_err();
        assert!(refused.contains(said), "{refused}");
    }
}
