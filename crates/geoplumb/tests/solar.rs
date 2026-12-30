use std::collections::HashSet;

use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    HorizonReport, HorizonReportSettings, RasterSrc, SolarEnergy, SolarEnergyOfPeriod, SolarOutput,
};
use geoplumb::{Bbox, Chunk, Crs, Engine, Error, Graph, NodeId, Transform as _, WindowReq};
use projicio_core::{Coord3d, Transform};
use terrano_core::{BandedRaster, ClearSky, Raster};
use topoi_core::Coord;

const CELL: f64 = 30.0;
const SIDE: usize = 41;
const LONGITUDE: f64 = 8.0;
const LATITUDE: f64 = 46.0;
const DATE: &str = "2026-06-21";
const SKY: ClearSky = ClearSky {
    linke_turbidity: 3.0,
    albedo: 0.2,
};

fn south_slope(epsg: u32) -> (RasterSrc, Bbox) {
    // a slope of 30 degrees facing south, whatever way the crs turns or stretches the ground
    // one degree of latitude at 46 north on wgs84
    let metres_per_degree = 111_149.0;
    let crs = Crs::from_epsg(epsg).unwrap();
    let (code, lonlat) = (format!("EPSG:{epsg}"), "EPSG:4326");
    let middle = Transform::new(lonlat, &code)
        .unwrap()
        .convert(Coord3d::new(LONGITUDE, LATITUDE, 0.0))
        .unwrap();
    let to_lonlat = Transform::new(&code, lonlat).unwrap();
    let half = SIDE as f64 * CELL / 2.0;
    let (west, north) = (middle.x - half, middle.y + half);
    let heights = (0..SIDE * SIDE)
        .map(|index| {
            let x = west + ((index % SIDE) as f64 + 0.5) * CELL;
            let y = north - ((index / SIDE) as f64 + 0.5) * CELL;
            let latitude = to_lonlat.convert(Coord3d::new(x, y, 0.0)).unwrap().y;
            (latitude - LATITUDE) * metres_per_degree * 30f64.to_radians().tan()
        })
        .collect();
    let dem = Raster::from_vec(SIDE, SIDE, heights, CELL, f64::NAN).unwrap();
    let source = RasterSrc::new(
        BandedRaster::new(vec![dem]).unwrap(),
        west,
        north,
        crs,
        ValueKind::Continuous,
    );
    let extent = Bbox::new(west, north - 2.0 * half, west + 2.0 * half, north);
    (source, extent)
}

async fn pull(
    source: RasterSrc,
    crs: Crs,
    extent: Bbox,
    date: &str,
    output: SolarOutput,
) -> geoplumb::Result<Chunk> {
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let element = SolarEnergy::new(crs, extent, date.into(), SKY, output);
    let node = graph.add_transform(input, Box::new(element));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox: extent,
        resolution: CELL,
        time: None,
    };
    engine.pull(node, request).await
}

async fn middle_value(epsg: u32, date: &str, output: SolarOutput) -> f64 {
    let (source, extent) = south_slope(epsg);
    let crs = Crs::from_epsg(epsg).unwrap();
    let chunk = pull(source, crs, extent, date, output).await.unwrap();
    let band = chunk.raster().unwrap().bands.band(0).unwrap().to_raster();
    band.unwrap().get(SIDE / 2, SIDE / 2).unwrap()
}

#[tokio::test]
async fn a_south_slope_gets_the_same_sun_in_every_projected_crs() {
    // utm 32n, web mercator with 1.44 map metres to the metre, polar stereographic turned by 53 degrees
    for epsg in [32632, 3857, 3413] {
        // hofierka and suri 2002 for a 30 degree south slope at 46 north on 21 june 2026
        let energy = middle_value(epsg, DATE, SolarOutput::Energy).await;
        assert!((energy - 8571.87).abs() < 17.0, "EPSG:{epsg}: {energy}");
        let hours = middle_value(epsg, DATE, SolarOutput::SunHours).await;
        assert!((hours - 12.95).abs() < 0.09, "EPSG:{epsg}: {hours}");
    }
}

#[tokio::test]
async fn the_sun_is_up_as_long_as_the_declination_of_the_full_date_gives() {
    // the declination is -8.2546 degrees by meeus chapter 25, so the day lasts 2 acos(-tan 46 tan -8.2546) / 15 hours
    let hours = middle_value(32632, "2026-10-14", SolarOutput::SunHours).await;
    assert!((hours - 10.848).abs() < 0.005, "{hours}");
}

#[tokio::test]
async fn a_height_the_crs_has_no_place_for_is_an_error() {
    // laea europe is a disc of 12740 km around 10 e 52 n
    let laea_europe = Crs::from_epsg(3035).unwrap();
    let west = 30_000_000.0;
    let north = 3_000_000.0;
    let side = SIDE as f64 * CELL;
    let level = Raster::from_vec(SIDE, SIDE, vec![0.0; SIDE * SIDE], CELL, f64::NAN).unwrap();
    let bands = BandedRaster::new(vec![level]).unwrap();
    let source = RasterSrc::new(
        bands,
        west,
        north,
        laea_europe.clone(),
        ValueKind::Continuous,
    );
    let extent = Bbox::new(west, north - side, west + side, north);
    let error = pull(source, laea_europe, extent, DATE, SolarOutput::Energy)
        .await
        .expect_err("a cell outside the projection got a value");
    assert!(error.to_string().contains("no place on earth"), "{error}");
}

#[test]
fn settings_the_model_has_no_answer_for_are_refused() {
    let refusal = |epsg: u32, date: &str, sky: ClearSky| {
        let (source, extent) = south_slope(32632);
        let mut graph = Graph::new();
        let input = graph.add_source(Box::new(source));
        let crs = Crs::from_epsg(epsg).unwrap();
        let element = SolarEnergy::new(crs, extent, date.into(), sky, SolarOutput::Energy);
        graph.add_transform(input, Box::new(element));
        match Engine::new(graph, 64 << 20) {
            Ok(_) => panic!("EPSG:{epsg} {date} {sky:?} was accepted"),
            Err(e) => e.to_string(),
        }
    };
    let turbidity = |linke_turbidity| ClearSky {
        linke_turbidity,
        ..SKY
    };
    assert!(refusal(4326, DATE, SKY).contains("needs a projected crs"));
    for wrong in ["2026-02-30", "21/06/2026", "172"] {
        assert!(refusal(32632, wrong, SKY).contains("YYYY-MM-DD"), "{wrong}");
    }
    assert!(refusal(32632, "1799-12-31", SKY).contains("1800 to 2200"));
    assert!(refusal(32632, DATE, turbidity(0.5)).contains("linke turbidity"));
    assert!(refusal(32632, DATE, turbidity(f64::NAN)).contains("linke turbidity"));
    assert!(refusal(32632, DATE, ClearSky { albedo: 1.5, ..SKY }).contains("albedo"));
}

fn a_day_on_level_ground(side: usize, nodata: f64) -> (Engine, NodeId, WindowReq) {
    let level = Raster::from_vec(side, side, vec![0.0; side * side], CELL, nodata).unwrap();
    let bands = BandedRaster::new(vec![level]).unwrap();
    let crs = Crs::from_epsg(32632).unwrap();
    let kind = ValueKind::Continuous;
    let source = RasterSrc::new(bands, 400_000.0, 5_200_000.0, crs.clone(), kind);
    let metres = side as f64 * CELL;
    let region = Bbox::new(
        400_000.0,
        5_200_000.0 - metres,
        400_000.0 + metres,
        5_200_000.0,
    );
    let mut graph = Graph::new();
    let input = graph.add_source(Box::new(source));
    let dates = "2026-06-01".into()..="2026-06-01".into();
    let element = SolarEnergyOfPeriod::new(crs, region, dates, SKY);
    let node = graph.add_transform(input, Box::new(element));
    let request = WindowReq {
        bbox: region,
        resolution: CELL,
        time: None,
    };
    (Engine::new(graph, 64 << 20).unwrap(), node, request)
}

#[tokio::test]
async fn a_cell_without_energy_keeps_the_nodata_value() {
    let (engine, node, request) = a_day_on_level_ground(5, -9999.0);
    let chunk = engine.pull(node, request).await.unwrap();
    let band = chunk.raster().unwrap().bands.band(0).unwrap().to_raster();
    let energy = band.unwrap();
    let has_value = |row, column| !energy.is_nodata(energy.get(row, column).unwrap());
    assert!(has_value(2, 2) && !has_value(0, 2), "{:?}", energy.data());
}

#[test]
fn another_place_or_date_is_another_identity() {
    let crs = || Crs::from_epsg(32632).unwrap();
    let region = Bbox::new(400_000.0, 5_190_000.0, 410_000.0, 5_200_000.0);
    let smaller = Bbox::new(400_000.0, 5_190_000.0, 405_000.0, 5_200_000.0);
    let report = |region: Bbox, x: f64, date: &str| {
        let settings = HorizonReportSettings {
            crs: crs(),
            region,
            point: Coord::new(x, 5_195_000.0),
            date: date.into(),
        };
        HorizonReport::new(settings).identity()
    };
    let period = |region: Bbox, first: &str, last: &str| {
        SolarEnergyOfPeriod::new(crs(), region, first.into()..=last.into(), SKY).identity()
    };
    let identities = [
        report(region, 402_000.0, DATE),
        report(smaller, 402_000.0, DATE),
        report(region, 403_000.0, DATE),
        report(region, 402_000.0, "2027-06-21"),
        period(region, "2026-01-01", "2026-12-31"),
        period(smaller, "2026-01-01", "2026-12-31"),
        period(region, "2026-02-01", "2026-12-31"),
        period(region, "2026-01-01", "2027-12-31"),
    ];
    let different: HashSet<&String> = identities.iter().collect();
    assert_eq!(different.len(), identities.len(), "{identities:?}");
}

#[tokio::test]
async fn a_map_tile_of_a_period_over_a_large_region_is_refused() {
    let (engine, node, request) = a_day_on_level_ground(40, f64::NAN);
    engine.pull_for_tile(node, request).await.unwrap();
    let (engine, node, request) = a_day_on_level_ground(300, f64::NAN);
    let Err(Error::SolarPeriodTooLarge { cells, .. }) = engine.pull_for_tile(node, request).await
    else {
        panic!("a tile of 90000 cells was not refused");
    };
    assert_eq!(cells, 90_000);
}
