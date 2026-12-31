use geoplumb::caps::ValueKind;
use geoplumb::element::Transform;
use geoplumb::elements::{
    FixedLevelsAre, GroundwaterBand, GroundwaterCover, GroundwaterLevel, GroundwaterModel,
    GroundwaterPollution, PollutionModel, PollutionSource, RasterSrc,
};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, WindowReq};
use terrano_core::{BandedRaster, Raster};

const COLUMNS: usize = 61;
const ROWS: usize = 11;
const WEST: f64 = 980_000.0;
const NORTH: f64 = 200_000.0;
const RIVER_LEVEL: f64 = 20.0;

fn region(cell: f64) -> Bbox {
    Bbox::new(
        WEST,
        NORTH - ROWS as f64 * cell,
        WEST + COLUMNS as f64 * cell,
        NORTH,
    )
}

fn model(crs: Crs, cell: f64) -> GroundwaterModel {
    GroundwaterModel {
        crs,
        region: region(cell),
        cover: GroundwaterCover::Unconfined,
        bands: vec![GroundwaterBand::Top, GroundwaterBand::FixedLevel],
        thickness_metres: 100.0,
        conductivity_metres_per_day: 5.0,
        recharge_mm_per_year: 730.5,
        storage: None,
        fixed_levels_are: FixedLevelsAre::Heights,
        wells: Vec::new(),
        pumping_days: None,
    }
}

fn engine_between_two_rivers(
    model: GroundwaterModel,
    cell: f64,
) -> geoplumb::Result<(Engine, NodeId)> {
    let raster = |value: fn(usize) -> f64| {
        let values = (0..COLUMNS * ROWS).map(|index| value(index % COLUMNS));
        Raster::from_vec(COLUMNS, ROWS, values.collect(), cell, f64::NAN).unwrap()
    };
    let rivers = raster(|column| match column {
        0 | 60 => RIVER_LEVEL,
        _ => f64::NAN,
    });
    let bands = BandedRaster::new(vec![raster(|_| 100.0), rivers]).unwrap();
    let mut graph = Graph::new();
    let source = RasterSrc::new(bands, WEST, NORTH, model.crs.clone(), ValueKind::Continuous);
    let input = graph.add_source(Box::new(source));
    let node = graph.add_transform(input, Box::new(GroundwaterLevel::new(model)));
    Ok((Engine::new(graph, 64 << 20)?, node))
}

#[tokio::test]
async fn rain_between_two_rivers_raises_the_level_in_metres_and_in_feet() {
    let feet = 1200.0 / 3937.0;
    // epsg 2263 is new york long island in us survey feet
    for (code, cell, cell_metres) in [(32618, 10.0, 10.0), (2263, 30.0, 30.0 * feet)] {
        let crs = Crs::from_epsg(code).unwrap();
        let (engine, node) = engine_between_two_rivers(model(crs, cell), cell).unwrap();
        let request = WindowReq {
            bbox: region(cell),
            resolution: cell,
            time: None,
        };
        let chunk = engine.pull(node, request).await.unwrap();
        let level = chunk.raster().unwrap().bands.band(0).unwrap().to_raster();
        let level = level.unwrap();
        for column in [0, 15, 30, 50] {
            let along = column as f64 * cell_metres;
            let length = 60.0 * cell_metres;
            // 730.5 mm a year are 2 mm a day
            let squared = RIVER_LEVEL * RIVER_LEVEL + 0.002 / 5.0 * along * (length - along);
            let got = level.get(5, column).unwrap();
            let expected = squared.sqrt();
            assert!(
                (got - expected).abs() < 1e-4,
                "epsg {code}, column {column}: {got} is not {expected}"
            );
        }
    }
}

#[test]
fn a_map_tile_of_a_large_region_is_refused() {
    let crs = Crs::from_epsg(32618).unwrap();
    let element = GroundwaterLevel::new(model(crs.clone(), 10.0));
    let window = |side: f64| WindowReq {
        bbox: Bbox::new(WEST, NORTH - side, WEST + side, NORTH),
        resolution: 10.0,
        time: None,
    };
    let any = geoplumb::Chunk::Raster(geoplumb::chunk::RasterChunk {
        bands: geoplumb::bands::RasterBands::from_rasters(vec![
            Raster::from_vec(1, 1, vec![1.0], 10.0, f64::NAN).unwrap(),
        ])
        .unwrap(),
        bbox: window(10.0).bbox,
        resolution: 10.0,
        crs,
    });
    assert!(element.check_tile_run(&window(4000.0), &any).is_ok());
    let refused = element.check_tile_run(&window(5000.0), &any).unwrap_err();
    assert!(refused.to_string().contains("250000 cells"), "{refused}");
}

#[test]
fn distances_that_are_wrong_on_the_ground_are_refused() {
    for (crs, reason) in [
        (Crs::wgs84(), "projected"),
        (Crs::web_mercator(), "mercator"),
    ] {
        let refused = engine_between_two_rivers(model(crs, 10.0), 10.0);
        let refused = refused.err().expect(reason);
        assert!(refused.to_string().contains(reason), "{refused}");
    }
    // world mercator is right at the equator and 1.45 times too long in the alps
    let in_the_alps = GroundwaterModel {
        region: Bbox::new(830_000.0, 5_790_000.0, 831_000.0, 5_791_000.0),
        ..model(Crs::from_epsg(3395).unwrap(), 10.0)
    };
    let refused = in_the_alps.check().unwrap_err().to_string();
    assert!(refused.contains("m on the ground"), "{refused}");
}

#[test]
fn another_conductivity_is_another_entry_in_a_shared_cache() {
    let identity = |conductivity_metres_per_day: f64| {
        let crs = Crs::from_epsg(32618).unwrap();
        let model = GroundwaterModel {
            conductivity_metres_per_day,
            ..model(crs, 10.0)
        };
        engine_between_two_rivers(model, 10.0)
            .unwrap()
            .0
            .graph_identity()
    };
    assert_eq!(identity(5.0), identity(5.0));
    assert_ne!(identity(5.0), identity(5.1));
}

#[test]
fn every_setting_of_a_pollutant_is_another_entry_in_a_shared_cache() {
    let mut water = model(Crs::from_epsg(32618).unwrap(), 10.0);
    water.bands.push(GroundwaterBand::Pollutant);
    let plain = PollutionModel {
        water,
        source: PollutionSource::Lasting,
        days: 100.0,
        porosity: 0.25,
        dispersivity_metres: 20.0,
        retardation: 1.0,
        half_life_days: None,
    };
    let with = |change: fn(&mut PollutionModel)| {
        let mut model = plain.clone();
        change(&mut model);
        GroundwaterPollution::new(model).identity()
    };
    let same = GroundwaterPollution::new(plain.clone()).identity();
    assert_eq!(with(|_| {}), same);
    let changes: [fn(&mut PollutionModel); 7] = [
        |model| model.water.recharge_mm_per_year = 1.0,
        |model| model.source = PollutionSource::Once,
        |model| model.days = 101.0,
        |model| model.porosity = 0.3,
        |model| model.dispersivity_metres = 21.0,
        |model| model.retardation = 2.0,
        |model| model.half_life_days = Some(900.0),
    ];
    for change in changes {
        assert_ne!(with(change), same);
    }
}
