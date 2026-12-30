use geoplumb::caps::{Dtype, ValueKind};
use geoplumb::elements::{
    FireArrivalTime, FirePath, FireSearch, FireSpreadRate, RasterSrc, StackedBands,
};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, NodeId, Transform, WindowReq};
use terrano_core::{
    BandedRaster, CellSpacing, ClassFuel, FireWeather, FuelMoisture, Raster, fire_spread,
};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Polygon, Ring};

const CELL: f64 = 20.0;
const WEST: f64 = 500_000.0;
const NORTH: f64 = 5_100_000.0;
const SIDE: usize = 60;
const RIVER_COLUMN: usize = 40;
const LAST_RIVER_ROW: usize = 45;
const TALL_GRASS: f64 = 3.0;
const WATER: f64 = 98.0;

fn center(row: usize, column: usize) -> Coord {
    Coord::new(
        WEST + (column as f64 + 0.5) * CELL,
        NORTH - (row as f64 + 0.5) * CELL,
    )
}

fn cells(row0: usize, column0: usize, row1: usize, column1: usize) -> Bbox {
    Bbox::new(
        WEST + column0 as f64 * CELL,
        NORTH - row1 as f64 * CELL,
        WEST + column1 as f64 * CELL,
        NORTH - row0 as f64 * CELL,
    )
}

fn weather() -> FireWeather {
    FireWeather {
        wind_metres_per_second: 4.0,
        wind_from_degrees: 270.0,
        moisture: FuelMoisture {
            dead: [0.06, 0.07, 0.08],
            living_grass: 0.6,
            living_shrubs: 0.9,
        },
    }
}

fn fuels() -> Vec<ClassFuel> {
    vec![ClassFuel {
        class: TALL_GRASS,
        fuel_model: TALL_GRASS,
        share_of_wind_at_flames: None,
    }]
}

fn rectangle(row0: f64, column0: f64, row1: f64, column1: f64) -> Polygon {
    let corners = [
        (row0, column0),
        (row1, column0),
        (row1, column1),
        (row0, column1),
        (row0, column0),
    ];
    let ring = corners.map(|(row, column)| Coord::new(WEST + column * CELL, NORTH - row * CELL));
    Polygon::new(Ring::new(ring.to_vec()), Vec::new())
}

fn search(starts: Vec<Coord>) -> FireSearch {
    FireSearch {
        crs: Crs::from_epsg(32632).unwrap(),
        region: cells(0, 0, SIDE, SIDE),
        weather: weather(),
        fuels: fuels(),
        starts,
        burning_area: Vec::new(),
    }
}

fn search_from(row: usize, column: usize) -> FireSearch {
    search(vec![center(row, column)])
}

fn source(value: impl Fn(usize, usize) -> f64, kind: ValueKind) -> RasterSrc {
    let values = (0..SIDE * SIDE)
        .map(|index| value(index / SIDE, index % SIDE))
        .collect();
    let raster = Raster::from_vec(SIDE, SIDE, values, CELL, f64::NAN).unwrap();
    RasterSrc::new(
        BandedRaster::new(vec![raster]).unwrap(),
        WEST,
        NORTH,
        Crs::from_epsg(32632).unwrap(),
        kind,
    )
}

// level ground of tall grass with a river from the north edge
fn engine_over(element: Box<dyn Transform>) -> geoplumb::Result<(Engine, NodeId)> {
    let mut graph = Graph::new();
    let heights = graph.add_source(Box::new(source(|_, _| 400.0, ValueKind::Continuous)));
    let fuel = |row: usize, column: usize| match column == RIVER_COLUMN && row <= LAST_RIVER_ROW {
        true => WATER,
        false => TALL_GRASS,
    };
    let fuel = graph.add_source(Box::new(source(fuel, ValueKind::Categorical)));
    let kinds = vec![ValueKind::Continuous, ValueKind::Categorical];
    let stacked = StackedBands::new(kinds, Dtype::F64);
    let stacked = graph.add_fanin(&[heights, fuel], Box::new(stacked));
    let node = graph.add_transform(stacked, element);
    Ok((Engine::new(graph, 64 << 20)?, node))
}

async fn pull(engine: &Engine, node: NodeId, bbox: Bbox) -> geoplumb::Result<Chunk> {
    let request = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    engine.pull(node, request).await
}

async fn band(engine: &Engine, node: NodeId, bbox: Bbox, index: usize) -> Vec<f64> {
    let chunk = pull(engine, node, bbox).await.unwrap();
    let raster = chunk.into_raster().unwrap();
    let band = raster.bands.band(index).unwrap().to_raster().unwrap();
    band.into_owned().into_data()
}

#[tokio::test]
async fn hours_are_the_way_with_the_wind_over_the_rate() {
    let (engine, node) = engine_over(Box::new(FireSpreadRate::new(weather(), fuels()))).unwrap();
    let whole = cells(0, 0, SIDE, SIDE);
    let rates = band(&engine, node, whole, 0).await;
    let headings = band(&engine, node, whole, 1).await;
    let rate = rates[20 * SIDE + 20];
    assert!((headings[20 * SIDE + 20] - 90.0).abs() < 1e-9);
    assert!(rates[20 * SIDE + RIVER_COLUMN].is_nan() && rates[0].is_nan());
    let part = band(&engine, node, cells(5, 30, 9, 50), 0).await;
    let cut: Vec<f64> = (5..9)
        .flat_map(|row| (30..50).map(move |column| row * SIDE + column))
        .map(|index| rates[index])
        .collect();
    assert_eq!(format!("{part:?}"), format!("{cut:?}"));

    let start = search(vec![center(20, 10)]);
    let (engine, node) = engine_over(Box::new(FireArrivalTime::new(start, 1000.0))).unwrap();
    let hours = band(&engine, node, whole, 0).await;
    let at = |row: usize, column: usize| hours[row * SIDE + column];
    let expected = 25.0 * CELL / rate / 60.0;
    assert!((at(20, 35) / expected - 1.0).abs() < 1e-9, "{}", at(20, 35));
    assert_eq!(at(20, 10), 0.0);
    assert!(at(20, RIVER_COLUMN).is_nan());
    assert!(at(20, 45) > at(50, 45));

    let all = FireArrivalTime::new(search_from(20, 10), 1000.0);
    let half = FireArrivalTime::new(search_from(20, 10), 0.5 * expected);
    // chunks are cached under it
    assert_ne!(all.identity(), half.identity());
    let (engine, node) = engine_over(Box::new(half)).unwrap();
    let first_half = band(&engine, node, whole, 0).await;
    let burnt = |hours: &&f64| !hours.is_nan();
    assert!(first_half[20 * SIDE + 21] > 0.0 && first_half[20 * SIDE + 24].is_nan());
    assert_eq!(
        first_half.iter().filter(burnt).count(),
        hours
            .iter()
            .filter(|hours| **hours <= 0.5 * expected)
            .count()
    );
}

async fn cells_burning_at_the_start(areas: Vec<Polygon>) -> geoplumb::Result<Vec<[usize; 2]>> {
    let burning = FireSearch {
        burning_area: areas,
        ..search(Vec::new())
    };
    let (engine, node) = engine_over(Box::new(FireArrivalTime::new(burning, 1000.0)))?;
    let chunk = pull(&engine, node, cells(0, 0, SIDE, SIDE)).await?;
    let raster = chunk.into_raster()?;
    let hours = raster.bands.band(0).unwrap().to_raster()?;
    let burning = (0..SIDE * SIDE).filter(|index| hours.data()[*index] == 0.0);
    Ok(burning.map(|index| [index / SIDE, index % SIDE]).collect())
}

#[tokio::test]
async fn a_fire_starts_from_every_cell_a_burning_area_touches() {
    // the second is smaller than a cell and has no centre of one in it
    let areas = vec![
        rectangle(9.7, 9.7, 29.3, 19.3),
        rectangle(50.7, 50.7, 51.3, 51.3),
    ];
    let expected: Vec<[usize; 2]> = (9..30)
        .flat_map(|row| (9..20).map(move |column| [row, column]))
        .chain([[50, 50], [50, 51], [51, 50], [51, 51]])
        .collect();
    assert_eq!(cells_burning_at_the_start(areas).await.unwrap(), expected);

    // a front half a cell wide over 20 rows, four columns to the east at its end
    let corners = [
        (10.1, 20.1),
        (30.1, 24.1),
        (30.1, 24.6),
        (10.1, 20.6),
        (10.1, 20.1),
    ];
    let ring = corners.map(|(row, column)| Coord::new(WEST + column * CELL, NORTH - row * CELL));
    let front = Polygon::new(Ring::new(ring.to_vec()), Vec::new());
    let burning = cells_burning_at_the_start(vec![front]).await.unwrap();
    for row in 10..=30 {
        assert!(burning.iter().any(|cell| cell[0] == row), "{row}");
    }
}

#[tokio::test]
async fn a_burning_area_that_sets_nothing_on_fire_is_refused_beside_one_that_does() {
    let on_land = || rectangle(9.7, 9.7, 19.3, 19.3);
    let river = RIVER_COLUMN as f64;
    let in_the_river = rectangle(10.2, river + 0.2, 20.8, river + 0.8);
    let outside = rectangle(10.2, 70.2, 20.8, 75.8);
    for useless in [in_the_river, outside] {
        let corner = useless.exterior().coords()[0];
        let error = cells_burning_at_the_start(vec![on_land(), useless]).await;
        let error = error.unwrap_err().to_string();
        let place = format!("the burning area at {}, {}", corner.x, corner.y);
        assert!(error.contains(&place), "{error}");
        assert!(error.contains("sets nothing on fire"), "{error}");
    }
}

#[tokio::test]
async fn the_way_of_a_fire_goes_round_the_end_of_a_river() {
    let element = FirePath::new(search(vec![center(20, 10)]), center(20, 50));
    let (engine, node) = engine_over(Box::new(element)).unwrap();
    let chunk = pull(&engine, node, cells(0, 0, SIDE, SIDE)).await.unwrap();
    let features = chunk.into_vector().unwrap().features;
    let FeatureGeometry::LineString(line) = &features[0].geometry else {
        panic!("{:?}", features[0].geometry);
    };
    let ends = [line.coords()[0], *line.coords().last().unwrap()];
    let expected = [center(20, 10), center(20, 50)];
    assert_eq!(ends.map(|at| [at.x, at.y]), expected.map(|at| [at.x, at.y]));
    let end_of_river = center(LAST_RIVER_ROW, RIVER_COLUMN).y;
    assert!(line.coords().iter().any(|at| at.y < end_of_river));

    let arrival = FireArrivalTime::new(search_from(20, 10), 1000.0);
    let (engine, node) = engine_over(Box::new(arrival)).unwrap();
    let hours = band(&engine, node, cells(20, 50, 21, 51), 0).await[0];
    assert_eq!(features[0].properties["hours"].as_f64(), Some(hours));
    assert_eq!(features[0].properties["reaches_edge"], true);

    // three cells, with the edge ten cells away
    let near = FirePath::new(search_from(20, 20), center(20, 23));
    let (engine, node) = engine_over(Box::new(near)).unwrap();
    let chunk = pull(&engine, node, cells(0, 0, SIDE, SIDE)).await.unwrap();
    let features = chunk.into_vector().unwrap().features;
    assert_eq!(features[0].properties["reaches_edge"], false);
}

#[tokio::test]
async fn a_start_in_water_a_place_out_of_reach_and_a_missing_start_are_named() {
    let whole = cells(0, 0, SIDE, SIDE);
    let in_water = search(vec![center(20, RIVER_COLUMN)]);
    let (engine, node) = engine_over(Box::new(FireArrivalTime::new(in_water, 1.0))).unwrap();
    let error = pull(&engine, node, whole).await.unwrap_err().to_string();
    assert!(error.contains("does not burn"), "{error}");

    let to_water = FirePath::new(search(vec![center(20, 10)]), center(20, RIVER_COLUMN));
    let (engine, node) = engine_over(Box::new(to_water)).unwrap();
    let error = pull(&engine, node, whole).await.unwrap_err().to_string();
    assert!(error.contains("is not reached"), "{error}");

    let refused = |element: FireArrivalTime| match engine_over(Box::new(element)) {
        Ok(_) => panic!("the search was not refused"),
        Err(error) => error.to_string(),
    };
    let nowhere = refused(FireArrivalTime::new(search(Vec::new()), 1.0));
    assert!(nowhere.contains("a point or an area"), "{nowhere}");
    let outside = refused(FireArrivalTime::new(search(vec![center(20, 70)]), 1.0));
    assert!(outside.contains("outside the region"), "{outside}");
    let web_mercator = FireSearch {
        crs: Crs::web_mercator(),
        ..search(vec![center(20, 10)])
    };
    let mercator = refused(FireArrivalTime::new(web_mercator, 1.0));
    assert!(mercator.contains("ground distances"), "{mercator}");
    // the alps in world mercator
    let world_mercator = FireSearch {
        crs: Crs::from_epsg(3395).unwrap(),
        region: Bbox::new(800_000.0, 5_800_000.0, 801_200.0, 5_801_200.0),
        ..search(vec![Coord::new(800_500.0, 5_800_500.0)])
    };
    let mercator = refused(FireArrivalTime::new(world_mercator, 1.0));
    assert!(
        mercator.contains("100 m in EPSG:3395 are 69 m"),
        "{mercator}"
    );
}

struct Slope {
    crs: Crs,
    columns: usize,
    rows: usize,
    cell: f64,
    west: f64,
    north: f64,
}

impl Slope {
    fn engine(
        &self,
        height: impl Fn(usize, usize) -> f64,
        element: Box<dyn Transform>,
    ) -> (Engine, NodeId) {
        let mut graph = Graph::new();
        let mut add = |value: &dyn Fn(usize, usize) -> f64, kind| {
            let cells = (0..self.rows * self.columns)
                .map(|index| value(index / self.columns, index % self.columns))
                .collect();
            let raster =
                Raster::from_vec(self.columns, self.rows, cells, self.cell, f64::NAN).unwrap();
            let bands = BandedRaster::new(vec![raster]).unwrap();
            let source = RasterSrc::new(bands, self.west, self.north, self.crs.clone(), kind);
            graph.add_source(Box::new(source))
        };
        let heights = add(&height, ValueKind::Continuous);
        let fuel = add(&|_, _| TALL_GRASS, ValueKind::Categorical);
        let kinds = vec![ValueKind::Continuous, ValueKind::Categorical];
        let stacked = Box::new(StackedBands::new(kinds, Dtype::F64));
        let stacked = graph.add_fanin(&[heights, fuel], stacked);
        let node = graph.add_transform(stacked, element);
        (Engine::new(graph, 64 << 20).unwrap(), node)
    }

    async fn whole(&self, engine: &Engine, node: NodeId, index: usize) -> Vec<f64> {
        let east = self.west + self.columns as f64 * self.cell;
        let south = self.north - self.rows as f64 * self.cell;
        let request = WindowReq {
            bbox: Bbox::new(self.west, south, east, self.north),
            resolution: self.cell,
            time: None,
        };
        let raster = engine.pull(node, request).await.unwrap();
        let raster = raster.into_raster().unwrap();
        let band = raster.bands.band(index).unwrap().to_raster().unwrap();
        band.into_owned().into_data()
    }
}

#[tokio::test]
async fn rates_of_a_raster_wider_than_a_chunk_are_those_of_the_whole() {
    let site = Slope {
        crs: Crs::from_epsg(32632).unwrap(),
        columns: 600,
        rows: 9,
        cell: CELL,
        west: WEST,
        north: NORTH,
    };
    let height =
        |row: usize, column: usize| 400.0 + 30.0 * (column as f64 / 7.0).sin() + 3.0 * row as f64;
    let element = Box::new(FireSpreadRate::new(weather(), fuels()));
    let (engine, node) = site.engine(height, element);
    let rates = site.whole(&engine, node, 0).await;
    let of = |values: Vec<f64>| Raster::from_vec(600, 9, values, CELL, f64::NAN).unwrap();
    let heights = (0..600 * 9).map(|index| height(index / 600, index % 600));
    let spacing = CellSpacing { x: CELL, y: CELL };
    let expected = fire_spread(
        &of(heights.collect()),
        &of(vec![TALL_GRASS; 600 * 9]),
        &fuels(),
        spacing,
        &weather(),
    );
    let expected = expected.unwrap().metres_per_minute.into_data();
    assert_eq!(format!("{rates:?}"), format!("{expected:?}"));
}

#[tokio::test]
async fn a_dem_in_degrees_has_the_slopes_of_its_metres() {
    // at 60 degrees a degree of longitude is half as long as one of latitude
    let cell = 0.001;
    let site = Slope {
        crs: Crs::wgs84(),
        columns: 21,
        rows: 21,
        cell,
        west: 10.0,
        north: 60.0 + 10.5 * cell,
    };
    let calm = FireWeather {
        wind_metres_per_second: 0.0,
        ..weather()
    };
    // rises as much a metre to the east as to the north
    let height = |row: usize, column: usize| {
        2000.0 + 0.3 * 111_000.0 * cell * (0.5 * column as f64 - row as f64)
    };
    let element = Box::new(FireSpreadRate::new(calm, fuels()));
    let (engine, node) = site.engine(height, element);
    let heading = site.whole(&engine, node, 1).await[10 * 21 + 10];
    assert!((heading - 45.0).abs() < 0.01, "{heading}");
}

#[tokio::test]
async fn a_fire_in_a_crs_in_feet_takes_the_hours_of_its_metres() {
    let hours_of = async |epsg: u32, cell: f64, west: f64, north: f64| {
        let site = Slope {
            crs: Crs::from_epsg(epsg).unwrap(),
            columns: 30,
            rows: 30,
            cell,
            west,
            north,
        };
        let side = 30.0 * cell;
        let search = FireSearch {
            crs: site.crs.clone(),
            region: Bbox::new(west, north - side, west + side, north),
            ..search(vec![Coord::new(west + 5.5 * cell, north - 15.5 * cell)])
        };
        let element = Box::new(FireArrivalTime::new(search, 1000.0));
        let (engine, node) = site.engine(|_, _| 100.0, element);
        site.whole(&engine, node, 0).await[15 * 30 + 25]
    };
    let feet_per_metre = 3937.0 / 1200.0;
    let metres = hours_of(32618, CELL, 500_000.0, 4_500_000.0).await;
    let feet = hours_of(2263, CELL * feet_per_metre, 990_000.0, 210_000.0).await;
    assert!(
        metres > 0.0 && (feet / metres - 1.0).abs() < 1e-9,
        "{feet} {metres}"
    );
}

#[tokio::test]
async fn an_overview_starts_the_fire_at_the_nearest_fuel() {
    // a start beside the border, where the larger cells have no slope, and an area smaller than one of them
    let from_area = FireSearch {
        burning_area: vec![rectangle(3.1, 3.1, 3.9, 3.9)],
        ..search(Vec::new())
    };
    for search in [search(vec![center(1, 1)]), from_area] {
        let (engine, node) = engine_over(Box::new(FireArrivalTime::new(search, 1000.0))).unwrap();
        for (cells_of_one, expected_starts) in [(4.0, 1), (32.0, 0)] {
            let request = WindowReq {
                bbox: cells(0, 0, SIDE, SIDE),
                resolution: cells_of_one * CELL,
                time: None,
            };
            let hours = engine.pull(node, request).await.unwrap();
            let hours = hours.into_raster().unwrap();
            let hours = hours.bands.band(0).unwrap().to_raster().unwrap();
            let starts = hours.data().iter().filter(|hours| **hours == 0.0).count();
            assert_eq!(starts, expected_starts, "{cells_of_one}");
        }
    }
}
