use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    OpRasters, OtherSource, RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpRun,
    RasterOpSummary,
};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, GeoKeyDirectory, Raster, SampleFormat, write_cog_bands,
};

const COLUMNS: usize = 101;
const ROWS: usize = 41;
const CELL: f64 = 10.0;
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;

fn write_raster(path: &Path, value: impl Fn(usize) -> f64) {
    write_raster_as(SampleFormat::F32, path, value);
}

fn write_raster_as(format: SampleFormat, path: &Path, value: impl Fn(usize) -> f64) {
    let values = (0..COLUMNS * ROWS).map(|cell| value(cell % COLUMNS));
    let raster = Raster::from_vec(COLUMNS, ROWS, values.collect(), CELL, f64::NAN).unwrap();
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: WEST,
        origin_y: NORTH,
        pixel_width: CELL,
        pixel_height: CELL,
        format,
        nodata: None,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(vec![raster]).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn opened(path: &Path) -> Arc<dyn Source> {
    Arc::new(CogSrc::open_file(path, ValueKind::Continuous, None).unwrap())
}

fn place(column: usize, row: usize) -> [f64; 2] {
    lonlat(column as f64 + 0.5, row as f64 + 0.5)
}

fn lonlat(columns_east: f64, rows_south: f64) -> [f64; 2] {
    let to_lonlat = projicio_core::Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let x = WEST + columns_east * CELL;
    let y = NORTH - rows_south * CELL;
    let point = to_lonlat
        .convert(projicio_core::Coord3d::new(x, y, 0.0))
        .unwrap();
    [point.x, point.y]
}

fn river(column: usize, level: f64) -> Value {
    let course: Vec<[f64; 2]> = (0..ROWS).map(|row| place(column, row)).collect();
    json!({ "value": level, "geometry": { "type": "LineString", "coordinates": course } })
}

fn point(column: usize, row: usize, value: f64) -> Value {
    json!({ "value": value, "geometry": { "type": "Point", "coordinates": place(column, row) } })
}

fn level_settings() -> Value {
    // between two rivers 1000 m apart, in a layer of 100 m on a bottom at 0
    json!({
        "kind": "groundwater_level",
        "fixed_levels": [river(0, 20.0), river(COLUMNS - 1, 10.0)],
        "thickness_metres": 100,
        "conductivity_metres_per_day": 5,
        "recharge_mm_per_year": 0,
    })
}

fn with(mut settings: Value, more: Value) -> Value {
    let more = more.as_object().unwrap().clone();
    settings.as_object_mut().unwrap().extend(more);
    settings
}

struct Ran {
    bands: Vec<Raster>,
    values: HashMap<String, f64>,
    notes: Vec<String>,
}

impl Ran {
    fn value(&self, name: &str) -> f64 {
        let value = self.values.get(name);
        *value.unwrap_or_else(|| panic!("no {name} in {:?}", self.values))
    }
}

fn bands_of(path: &Path) -> Vec<Raster> {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let finest = &reader.levels()[0];
    let window = reader.read_window_bands(0, 0, 0, finest.width, finest.height);
    window.unwrap().bands().to_vec()
}

fn flat_ground(directory: &Path) -> PathBuf {
    let path = directory.join("ground.tif");
    write_raster(&path, |_| 100.0);
    path
}

async fn run_with(
    directory: &Path,
    op: Value,
    others: HashMap<String, OtherSource>,
) -> Result<Ran, String> {
    let request = RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    };
    let rasters = OpRasters::new(opened(&flat_ground(directory)), others);
    let run = RasterOpRun::open(rasters, &request, RasterOpLimits::NONE);
    let run = run.map_err(|refusal| refusal.to_string())?;
    let output = directory.join("result.tif");
    let RasterOpSummary::Report { values, notes, .. } = run.write(&output).await? else {
        panic!("groundwater has a report");
    };
    let values = values.into_iter().map(|row| (row.name, row.value));
    Ok(Ran {
        bands: bands_of(&output),
        values: values.collect(),
        notes,
    })
}

async fn run(directory: &Path, op: Value) -> Result<Ran, String> {
    run_with(directory, op, HashMap::new()).await
}

#[tokio::test]
async fn the_level_between_two_rivers_is_the_parabola_of_dupuit() {
    let directory = tempfile::tempdir().unwrap();
    let ran = run(directory.path(), level_settings()).await.unwrap();
    assert_eq!(ran.bands.len(), 1);
    for column in 0..COLUMNS {
        let expected = (400.0 - 3.0 * column as f64).sqrt();
        let got = ran.bands[0].get(20, column).unwrap();
        assert!(
            (got - expected).abs() < 0.001,
            "column {column}: {got} is not {expected}"
        );
    }
    // half the conductivity times the difference of the squares over the distance, on 41 rows of 10 m
    let flow = 0.5 * 5.0 * 300.0 / 1000.0 * 410.0;
    for name in ["In: from rivers and lakes", "Out: to rivers and lakes"] {
        assert!(
            (ran.value(name) / flow - 1.0).abs() < 1e-4,
            "{:?}",
            ran.values
        );
    }
    assert!(ran.value("Difference between in and out") < 0.001);
    assert!(ran.notes[0].contains("leaves out"));
}

#[tokio::test]
async fn a_raster_counts_where_it_has_a_value_and_the_number_elsewhere() {
    let directory = tempfile::tempdir().unwrap();
    let conductivity = directory.path().join("conductivity.tif");
    write_raster(
        &conductivity,
        |column| if column > 50 { 50.0 } else { f64::NAN },
    );
    let others = HashMap::from([(
        "sand".to_string(),
        OtherSource {
            source: opened(&conductivity),
            metres_per_height_unit: None,
        },
    )]);
    let op = with(level_settings(), json!({ "conductivity_raster": "sand" }));
    let ran = run_with(directory.path(), op, others).await.unwrap();
    // 505 m at 5 m a day and then 495 m at 50
    let flow = 0.5 * 300.0 / (505.0 / 5.0 + 495.0 / 50.0) * 410.0;
    let got = ran.value("In: from rivers and lakes");
    assert!((got / flow - 1.0).abs() < 0.01, "{got} is not {flow}");
}

#[tokio::test]
async fn depths_below_the_ground_give_the_same_level_as_heights() {
    let directory = tempfile::tempdir().unwrap();
    let as_heights = run(directory.path(), level_settings()).await.unwrap();
    let depths = json!({
        "fixed_levels": [river(0, 80.0), river(COLUMNS - 1, 90.0)],
        "fixed_levels_are": "depths_below_ground",
    });
    let as_depths = run(directory.path(), with(level_settings(), depths)).await;
    let pairs = as_heights.bands[0].data().iter();
    for (one, other) in pairs.zip(as_depths.unwrap().bands[0].data()) {
        assert!((one - other).abs() < 1e-3, "{one} is not {other}");
    }
}

#[tokio::test]
async fn a_well_lowers_the_level_and_takes_water_from_storage_first() {
    let directory = tempfile::tempdir().unwrap();
    let wells = json!({ "wells": [point(50, 20, 40.0)] });
    let lasting = run(directory.path(), with(level_settings(), wells.clone()));
    let lasting = lasting.await.unwrap();
    assert_eq!(lasting.bands.len(), 2);
    assert!((lasting.value("Out: pumped by wells") - 40.0).abs() < 1e-9);
    let time = json!({ "pumping_days": 1, "storage": 0.2 });
    let after_a_day = with(with(level_settings(), wells), time);
    let after_a_day = run(directory.path(), after_a_day).await.unwrap();
    let stored = after_a_day.value("In: from water stored in the ground");
    assert!((stored / 40.0 - 1.0).abs() < 0.01, "{stored}");
    let fall = |ran: &Ran| ran.bands[1].get(20, 50).unwrap();
    assert!(fall(&after_a_day) > 0.05, "{}", fall(&after_a_day));
    assert!(fall(&lasting) > 1.5 * fall(&after_a_day));
}

#[tokio::test]
async fn the_level_falls_most_at_the_well_and_the_report_has_that_fall() {
    let directory = tempfile::tempdir().unwrap();
    for (pumped, name, sign) in [
        (40.0, "Largest fall of the level by the wells", 1.0),
        (-40.0, "Largest rise of the level by the wells", -1.0),
    ] {
        let op = with(
            level_settings(),
            json!({ "wells": [point(30, 10, pumped)] }),
        );
        let ran = run(directory.path(), op).await.unwrap();
        let changes = ran.bands[1].data().iter().map(|fall| sign * fall);
        let (cell, largest) = changes
            .enumerate()
            .max_by(|(_, one), (_, other)| one.total_cmp(other))
            .unwrap();
        assert_eq!((cell / COLUMNS, cell % COLUMNS), (10, 30));
        assert!(largest > 0.1, "{largest}");
        assert_same(ran.value(name), largest);
    }
}

#[tokio::test]
async fn one_lake_without_rain_gives_a_level_lake_of_groundwater() {
    let directory = tempfile::tempdir().unwrap();
    let op = with(
        level_settings(),
        json!({ "fixed_levels": [river(0, 20.0)] }),
    );
    let ran = run(directory.path(), op).await.unwrap();
    assert_eq!(ran.value("Difference between in and out"), 0.0);
    for level in ran.bands[0].data() {
        assert!((level - 20.0).abs() < 1e-6, "{level}");
    }
}

#[tokio::test]
async fn settings_that_give_no_level_are_refused_with_the_reason() {
    let directory = tempfile::tempdir().unwrap();
    let cases = [
        (json!({ "pumping_days": 1, "storage": 0.2 }), "needs wells"),
        (
            json!({ "pumping_days": 1, "wells": [point(50, 20, 40.0)] }),
            "needs the storage",
        ),
        (json!({ "wells": [river(50, 40.0)] }), "a well is a point"),
        (json!({ "wells": [point(0, 20, 40.0)] }), "river or lake"),
        (json!({ "wells": [point(50, 20, 1e6)] }), "runs dry"),
        (json!({ "depth": 3 }), "no setting depth"),
    ];
    for (settings, reason) in cases {
        let refused = run(directory.path(), with(level_settings(), settings)).await;
        let refused = refused.err().expect(reason);
        assert!(refused.contains(reason), "{refused}");
    }
}

fn pollution_settings() -> Value {
    let pollution = json!({
        "kind": "groundwater_pollution",
        "conductivity_metres_per_day": 50,
        "pollutant": [point(20, 20, 1000.0)],
        "source": "once",
        "days": 200,
        "dispersivity_metres": 10,
    });
    with(level_settings(), pollution)
}

impl Ran {
    fn has_note(&self, words: &str) -> bool {
        self.notes.iter().any(|note| note.contains(words))
    }
}

#[tokio::test]
async fn a_pollutant_drifts_to_the_lower_river_and_its_kilograms_add_up() {
    let directory = tempfile::tempdir().unwrap();
    let ran = run(directory.path(), pollution_settings()).await.unwrap();
    // one cell with a quarter of 18.4 m of water
    let depth = (400.0f64 - 60.0).sqrt();
    let at_start = 100.0 * depth * 0.25;
    let got = ran.value("In the ground at the start");
    assert!(
        (got / at_start - 1.0).abs() < 1e-4,
        "{got} is not {at_start}"
    );
    let concentrations = ran.bands[0].data();
    let mass = |cell: usize| concentrations[cell] * (400.0 - 3.0 * (cell % COLUMNS) as f64).sqrt();
    let polluted = (0..concentrations.len()).filter(|cell| concentrations[*cell].is_finite());
    let (mut total, mut moment, mut across) = (0.0, 0.0, 0.0);
    for cell in polluted {
        total += mass(cell);
        moment += mass(cell) * (cell % COLUMNS) as f64;
        across += mass(cell) * ((cell / COLUMNS) as f64 - 20.0).powi(2) * CELL * CELL;
    }
    // darcy's flow over the depth and the porosity, summed over the way it takes 200 days for
    let flow = 0.5 * 50.0 * 300.0 / 1000.0;
    let (mut column, mut days) = (20.0, 0.0);
    while days < 200.0 {
        let speed = flow / ((400.0f64 - 3.0 * column).sqrt() * 0.25);
        column += speed / CELL;
        days += 1.0;
    }
    let mean_column = moment / total;
    assert!(
        (mean_column - column).abs() < 1.5,
        "{mean_column} is not {column}"
    );
    // the variance across the flow is twice the way times a tenth of the 10 m along it
    let expected = 2.0 * (mean_column - 20.0) * CELL;
    let across = across / total;
    assert!(
        (across / expected - 1.0).abs() < 0.1,
        "{across} is not {expected}"
    );
    assert!(ran.value("Difference between put in and accounted for") < 0.001);
    assert!(ran.has_note("float or sink"));
    assert!(ran.has_note("day 200 alone"));
}

#[tokio::test]
async fn a_well_shows_its_concentration_and_a_river_in_the_way_says_what_it_hides() {
    let directory = tempfile::tempdir().unwrap();
    let hides = "ground behind one comes out clean even where it is not";
    let op = json!({ "days": 150, "source": "lasting", "wells": [point(45, 20, 20.0)] });
    let op = with(pollution_settings(), op);
    let open = run(directory.path(), op.clone()).await.unwrap();
    let at_the_well = open.value("Concentration at well 1");
    assert!(at_the_well > 1.0, "{at_the_well}");
    assert_same(at_the_well, open.bands[0].get(20, 45).unwrap());
    assert!(!open.has_note(hides), "{:?}", open.notes);

    let rivers = [river(0, 20.0), river(35, 17.0), river(COLUMNS - 1, 10.0)];
    let op = with(op, json!({ "fixed_levels": rivers }));
    let behind_a_river = run(directory.path(), op).await.unwrap();
    assert_eq!(behind_a_river.value("Concentration at well 1"), 0.0);
    assert!(behind_a_river.value("Reached rivers and lakes") > 0.0);
    assert!(behind_a_river.has_note(hides), "{:?}", behind_a_river.notes);
}

#[tokio::test]
async fn of_many_wells_the_ten_with_the_highest_concentrations_are_shown_with_their_numbers() {
    let directory = tempfile::tempdir().unwrap();
    // from far down the flow up to the pollutant in column 20
    let wells: Vec<Value> = (0..12).map(|n| point(75 - 5 * n, 20, 0.1)).collect();
    let op = with(
        pollution_settings(),
        json!({ "wells": wells, "source": "lasting" }),
    );
    let ran = run(directory.path(), op).await.unwrap();
    let shown = |number: usize| ran.values.get(&format!("Concentration at well {number}"));
    assert_eq!((shown(1), shown(2)), (None, None));
    for number in 3..=12 {
        let on_the_map = ran.bands[0].get(20, 80 - 5 * number).unwrap();
        assert_same(*shown(number).unwrap(), on_the_map);
    }
    assert_eq!(shown(12), Some(&1000.0));
    assert!(ran.has_note("the 10 wells with the highest concentrations of 12"));
}

#[tokio::test]
async fn a_polluted_point_counts_as_a_cell_and_the_report_says_so() {
    let directory = tempfile::tempdir().unwrap();
    let whole_cell = "counts as a whole cell, 10 m wide";
    let ran = run(directory.path(), pollution_settings()).await.unwrap();
    assert!(ran.has_note(whole_cell), "{:?}", ran.notes);
    let [west, north] = place(20, 20);
    let [east, south] = place(22, 22);
    let ring = [
        [west, north],
        [east, north],
        [east, south],
        [west, south],
        [west, north],
    ];
    let place = json!({ "value": 1000, "geometry": { "type": "Polygon", "coordinates": [ring] } });
    let op = with(pollution_settings(), json!({ "pollutant": [place] }));
    let ran = run(directory.path(), op).await.unwrap();
    assert!(!ran.has_note(whole_cell), "{:?}", ran.notes);
}

#[tokio::test]
async fn a_river_and_a_polluted_point_on_the_edges_of_cells_are_used() {
    let directory = tempfile::tempdir().unwrap();
    let on_the_edges = |columns_east: f64, level: f64| {
        let course = [lonlat(columns_east, 0.0), lonlat(columns_east, ROWS as f64)];
        json!({ "value": level, "geometry": { "type": "LineString", "coordinates": course } })
    };
    let corner = lonlat(30.0, 20.0);
    let point = json!({ "value": 1000, "geometry": { "type": "Point", "coordinates": corner } });
    let op = json!({
        "fixed_levels": [on_the_edges(1.0, 20.0), on_the_edges(100.0, 10.0)],
        "pollutant": [point],
    });
    let ran = run(directory.path(), with(pollution_settings(), op))
        .await
        .unwrap();
    assert!(ran.value("In the ground at the start") > 0.0);
    for not_used in [
        "Rivers and lakes that were not used",
        "Polluted places that were not used",
    ] {
        assert!(!ran.values.contains_key(not_used), "{:?}", ran.values);
    }
}

#[tokio::test]
async fn the_dispersivity_has_to_be_chosen() {
    let ops = geoplumb_server::raster_op::published_ops();
    let of_pollution = |op: &&Value| op["kind"] == "groundwater_pollution";
    let op = ops.iter().find(of_pollution).unwrap();
    let required = op["required"].as_array().unwrap();
    assert!(required.contains(&json!("dispersivity_metres")));
    assert!(
        op["properties"]["dispersivity_metres"]
            .get("default")
            .is_none()
    );

    let directory = tempfile::tempdir().unwrap();
    let mut settings = pollution_settings();
    settings
        .as_object_mut()
        .unwrap()
        .remove("dispersivity_metres");
    let refused = run(directory.path(), settings).await.err().unwrap();
    assert!(refused.contains("dispersivity_metres"), "{refused}");
    let mut layer_op = pollution_of_a_layer();
    layer_op
        .as_object_mut()
        .unwrap()
        .remove("dispersivity_metres");
    let refused = layer(directory.path(), &layer_op, 0);
    assert!(!refused.status.success());
    let refused = String::from_utf8_lossy(&refused.stderr);
    assert!(refused.contains("dispersivity_metres"), "{refused}");
}

async fn run_with_raster(op: Value, setting: &str, value: impl Fn(usize) -> f64) -> Ran {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("other.tif");
    write_raster(&path, value);
    let other = OtherSource {
        source: opened(&path),
        metres_per_height_unit: None,
    };
    let others = HashMap::from([("other".to_string(), other)]);
    let op = with(op, json!({ setting: "other" }));
    run_with(directory.path(), op, others).await.unwrap()
}

#[tokio::test]
async fn cover_rain_and_the_raster_of_the_bottom_change_the_flow_as_worked_out_by_hand() {
    let directory = tempfile::tempdir().unwrap();
    let near = |got: f64, expected: f64| {
        assert!(
            (got / expected - 1.0).abs() < 1e-4,
            "{got} is not {expected}"
        )
    };
    let from_rivers = "In: from rivers and lakes";
    // a full layer of 100 m, 10 m of fall on 1000 m
    let confined = with(level_settings(), json!({ "cover": "confined" }));
    let confined = run(directory.path(), confined).await.unwrap();
    near(
        confined.value(from_rivers),
        5.0 * 100.0 * 10.0 / 1000.0 * 410.0,
    );
    assert!(confined.value("Area where the level is below the cover") > 0.0);

    let bottom = run_with_raster(level_settings(), "bottom_raster", |_| 5.0).await;
    let squares = 15.0f64.powi(2) - 5.0f64.powi(2);
    near(
        bottom.value(from_rivers),
        0.5 * 5.0 * squares / 1000.0 * 410.0,
    );

    // the rivers take 99 of the 101 columns
    let square_metres = 990.0 * 410.0;
    let rain = with(level_settings(), json!({ "recharge_mm_per_year": 365.25 }));
    let rain = run(directory.path(), rain).await.unwrap();
    near(rain.value("In: rain that seeps in"), 0.001 * square_metres);
    let rain = run_with_raster(level_settings(), "recharge_raster", |_| 730.5).await;
    near(rain.value("In: rain that seeps in"), 0.002 * square_metres);
}

#[tokio::test]
async fn the_raster_of_the_storage_counts_in_place_of_its_number() {
    let directory = tempfile::tempdir().unwrap();
    let pumped = json!({ "wells": [point(50, 20, 40.0)], "pumping_days": 1, "storage": 0.2 });
    let of = |storage: f64| {
        with(
            with(level_settings(), pumped.clone()),
            json!({ "storage": storage }),
        )
    };
    let fall = |ran: Ran| ran.bands[1].get(20, 50).unwrap();
    let expected = fall(run(directory.path(), of(0.05)).await.unwrap());
    let other = fall(run(directory.path(), of(0.2)).await.unwrap());
    let got = fall(run_with_raster(of(0.2), "storage_raster", |_| 0.05).await);
    assert!(
        (got / expected - 1.0).abs() < 1e-5,
        "{got} is not {expected}"
    );
    assert!(expected > 1.15 * other, "{expected} and {other}");
}

#[tokio::test]
async fn every_setting_of_the_pollutant_changes_the_result() {
    let directory = tempfile::tempdir().unwrap();
    let run = async |more: Value| {
        let op = with(pollution_settings(), more);
        run(directory.path(), op).await.unwrap()
    };
    let (at_start, highest) = ("In the ground at the start", "Highest concentration");
    let plain = run(json!({})).await;
    for more in [json!({ "porosity": 0.5 }), json!({ "retardation": 2 })] {
        let twice = run(more).await.value(at_start) / plain.value(at_start);
        assert!((twice - 2.0).abs() < 1e-9, "{twice}");
    }
    let narrow = run(json!({ "dispersivity_metres": 3 })).await;
    assert!(narrow.value(highest) > 1.5 * plain.value(highest));
    let too_large = "do not use this result to call a well clean. Use cells of at most";
    assert!(
        narrow.has_note(&format!("{too_large} 1.5 m.")),
        "{:?}",
        narrow.notes
    );
    // the cells are 10 m wide
    assert!(
        plain.has_note(&format!("{too_large} 5 m.")),
        "{:?}",
        plain.notes
    );
    assert!(
        !run(json!({ "dispersivity_metres": 11 }))
            .await
            .has_note(too_large)
    );
    assert!(
        run(json!({ "dispersivity_metres": 0 }))
            .await
            .has_note("No cells are small enough")
    );
    // 200 days are two half lives
    let broken_down = run(json!({ "half_life_days": 100 }))
        .await
        .value("Broken down");
    let share = broken_down / plain.value(at_start);
    assert!((share - 0.75).abs() < 0.001, "{share}");
    let lasting = run(json!({ "source": "lasting" })).await;
    assert!(lasting.value("Added by the source") > lasting.value(at_start));
}

#[tokio::test]
async fn input_that_is_not_used_is_in_the_report() {
    let directory = tempfile::tempdir().unwrap();
    let plain = run(directory.path(), level_settings()).await.unwrap();
    let not_used = "Rivers and lakes that were not used";
    assert!(!plain.values.contains_key(not_used), "{:?}", plain.values);
    // the last one is a pond of 2 m between the middles of cells
    let [west, north] = place(30, 10);
    let [east, south] = place(31, 11);
    let at = |x: f64, y: f64| [west + x * (east - west), north + y * (south - north)];
    let pond = [
        at(0.4, 0.4),
        at(0.6, 0.4),
        at(0.6, 0.6),
        at(0.4, 0.6),
        at(0.4, 0.4),
    ];
    let pond = json!({ "value": 15, "geometry": { "type": "Polygon", "coordinates": [pond] } });
    let rivers = [
        river(0, 20.0),
        river(COLUMNS - 1, 10.0),
        river(300, 12.0),
        pond,
    ];
    let op = with(level_settings(), json!({ "fixed_levels": rivers }));
    let ran = run(directory.path(), op).await.unwrap();
    assert_eq!(ran.value(not_used), 2.0);

    let high = json!({ "fixed_levels": [river(0, 120.0), river(COLUMNS - 1, -5.0)] });
    let ran = run(directory.path(), with(level_settings(), high))
        .await
        .unwrap();
    for name in ["above the ground", "below the layer"] {
        let area = ran.value(&format!("Area of rivers and lakes {name}"));
        assert_eq!(area, 4100.0);
    }

    let half = |column: usize| if column > 50 { 5.0 } else { f64::NAN };
    let ran = run_with_raster(level_settings(), "conductivity_raster", half).await;
    let filled = ran.value("Area where a raster has no value and the number was used");
    assert_eq!(filled, 51.0 * 410.0 * CELL);

    let places =
        json!({ "pollutant": [point(20, 20, 1000.0), point(0, 5, 10.0), point(300, 5, 10.0)] });
    let ran = run(directory.path(), with(pollution_settings(), places))
        .await
        .unwrap();
    assert_eq!(ran.value("Polluted area that was left out"), 100.0);
    assert_eq!(ran.value("Polluted places that were not used"), 1.0);
}

#[test]
fn a_run_over_its_memory_or_time_is_refused_before_it_starts() {
    let directory = tempfile::tempdir().unwrap();
    let ground = flat_ground(directory.path());
    for op in [level_settings(), pollution_settings()] {
        let open = |cell_size: f64, limits: RasterOpLimits| {
            let request = RasterOpRequest {
                op: op.clone(),
                region: None,
                cell_size_metres: Some(cell_size),
                metres_per_height_unit: None,
            };
            let rasters = OpRasters::new(opened(&ground), HashMap::new());
            RasterOpRun::open(rasters, &request, limits)
        };
        let memory = |cell_size: f64| match open(cell_size, RasterOpLimits::NONE) {
            Ok(run) => run.memory_bytes() as f64,
            Err(refusal) => panic!("{refusal}"),
        };
        // 5.3 million cells took 424 bytes each in the kernel
        let more_cells = (COLUMNS * ROWS) as f64 * (100.0 - 1.0);
        assert!(memory(1.0) - memory(10.0) > 450.0 * more_cells);
        let short_of_memory = RasterOpLimits {
            memory_bytes: memory(1.0) as u64 / 2,
            ..RasterOpLimits::NONE
        };
        let short_of_time = RasterOpLimits {
            time: std::time::Duration::from_secs(20),
            ..RasterOpLimits::NONE
        };
        for limits in [short_of_memory, short_of_time] {
            let refused = open(1.0, limits).err().expect("414100 cells are too many");
            assert!(
                matches!(refused, RasterOpRefusal::TooLarge { .. }),
                "{refused}"
            );
        }
    }
}

#[test]
fn the_time_of_a_level_grows_with_the_water_the_layer_lets_through() {
    let directory = tempfile::tempdir().unwrap();
    let ground = flat_ground(directory.path());
    let seconds = |thickness: f64, conductivity: f64| {
        let layer = json!({
            "thickness_metres": thickness,
            "conductivity_metres_per_day": conductivity,
        });
        let request = RasterOpRequest {
            op: with(level_settings(), layer),
            region: None,
            cell_size_metres: Some(1.0),
            metres_per_height_unit: None,
        };
        let rasters = OpRasters::new(opened(&ground), HashMap::new());
        let run = RasterOpRun::open(rasters, &request, RasterOpLimits::NONE);
        let run = run.map_err(|refusal| refusal.to_string()).unwrap();
        run.estimated_time().as_secs_f64()
    };
    let cells = (COLUMNS * ROWS) as f64 * 100.0;
    // a plain with 50 m of gravel took 274 microseconds a cell, the alps with 25 m of sand at most 33
    assert!(seconds(50.0, 50.0) > 274e-6 * cells);
    let of_sand = seconds(25.0, 10.0);
    assert!(
        of_sand > 33e-6 * cells && of_sand < 70e-6 * cells,
        "{of_sand}"
    );
}

#[test]
fn memory_counts_the_corners_of_every_shape() {
    let directory = tempfile::tempdir().unwrap();
    let ground = flat_ground(directory.path());
    let memory = |op: Value| {
        let request = RasterOpRequest {
            op,
            region: None,
            cell_size_metres: None,
            metres_per_height_unit: None,
        };
        let rasters = OpRasters::new(opened(&ground), HashMap::new());
        let run = RasterOpRun::open(rasters, &request, RasterOpLimits::NONE);
        run.map_err(|refusal| refusal.to_string())
            .unwrap()
            .memory_bytes()
    };
    let places = vec![place(50, 20); 5000];
    let places =
        json!([{ "value": 1, "geometry": { "type": "MultiPoint", "coordinates": places } }]);
    for (op, setting) in [
        (level_settings(), "wells"),
        (level_settings(), "fixed_levels"),
        (pollution_settings(), "pollutant"),
    ] {
        let more = memory(with(op.clone(), json!({ setting: places }))) - memory(op);
        assert!(more > 2_000_000, "{setting}: {more}");
    }
}

fn as_toml(value: &Value) -> String {
    match value {
        Value::Object(fields) => {
            let fields = fields
                .iter()
                .map(|(name, value)| format!("{name} = {}", as_toml(value)));
            format!("{{ {} }}", fields.collect::<Vec<_>>().join(", "))
        }
        Value::Array(entries) => {
            let entries = entries.iter().map(as_toml);
            format!("[{}]", entries.collect::<Vec<_>>().join(", "))
        }
        Value::Number(number) => format!("{:?}", number.as_f64().unwrap()),
        text => text.to_string(),
    }
}

fn layer(directory: &Path, op: &Value, cells_around: usize) -> std::process::Output {
    let settings = op.as_object().unwrap().iter();
    let settings = settings.map(|(name, value)| format!("{name} = {}\n", as_toml(value)));
    let margin = cells_around as f64 * CELL;
    let edges = [
        WEST - margin,
        NORTH - ROWS as f64 * CELL - margin,
        WEST + COLUMNS as f64 * CELL + margin,
        NORTH + margin,
    ];
    let text = format!(
        "[[layer]]\nname = \"water\"\nsource = {{ kind = \"cog\", path = {:?} }}\n\
         gray = {{ min = 0.0, max = 100.0 }}\n\
         work_area = {{ crs = \"EPSG:32632\", region = {edges:?}, resolution = 10.0 }}\n\
         [[layer.op]]\n{}",
        directory.join("ground.tif").display().to_string(),
        settings.collect::<String>(),
    );
    let layers = directory.join("layers.toml");
    std::fs::write(&layers, text).unwrap();
    let bbox = edges.map(|edge| edge.to_string()).join(",");
    std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
        .args(["run", layers.to_str().unwrap(), "water"])
        .args(["--bbox", &bbox, "--crs", "EPSG:32632", "--resolution", "10"])
        .args(["-o", directory.join("layer.tif").to_str().unwrap()])
        .output()
        .unwrap()
}

fn layer_bands(directory: &Path, op: &Value, cells_around: usize) -> Vec<Raster> {
    let run = layer(directory, op, cells_around);
    assert!(run.status.success(), "{run:?}");
    bands_of(&directory.join("layer.tif"))
}

fn pollution_of_a_layer() -> Value {
    let mut water = level_settings();
    water.as_object_mut().unwrap().remove("kind");
    water["conductivity_metres_per_day"] = json!(50);
    let mut pollution = pollution_settings();
    for name in water.as_object().unwrap().keys() {
        pollution.as_object_mut().unwrap().remove(name);
    }
    pollution["water"] = water;
    pollution
}

fn assert_same(got: f64, expected: f64) {
    let is_same = (got.is_nan() && expected.is_nan()) || (got - expected).abs() < 1e-9;
    assert!(is_same, "{got} is not {expected}");
}

#[tokio::test]
async fn a_layer_with_the_same_settings_has_the_same_cells() {
    let directory = tempfile::tempdir().unwrap();
    let wells = json!({ "wells": [point(50, 20, 40.0)] });
    let level = with(level_settings(), wells);
    for (op, layer_op) in [
        (level.clone(), level),
        (pollution_settings(), pollution_of_a_layer()),
    ] {
        let expected = run(directory.path(), op).await.unwrap();
        let bands = layer_bands(directory.path(), &layer_op, 0);
        assert_eq!(bands.len(), expected.bands.len());
        for (band, expected) in bands.iter().zip(&expected.bands) {
            for (got, expected) in band.data().iter().zip(expected.data()) {
                assert_same(*got, *expected);
            }
        }
    }
}

#[tokio::test]
async fn cells_around_the_raster_have_no_level_and_give_no_water() {
    // a tiff of whole numbers without a nodata value reads as 0 outside the raster
    const AROUND: usize = 5;
    let directory = tempfile::tempdir().unwrap();
    let ground = directory.path().join("ground.tif");
    write_raster_as(SampleFormat::U8, &ground, |_| 100.0);
    let bands = |around: usize| layer_bands(directory.path(), &level_settings(), around);
    let (exact, wide) = (&bands(0)[0], &bands(AROUND)[0]);
    assert_eq!(wide.width(), COLUMNS + 2 * AROUND);
    for (cell, &got) in wide.data().iter().enumerate() {
        let (row, column) = (cell / wide.width(), cell % wide.width());
        let is_inside =
            (AROUND..AROUND + ROWS).contains(&row) && (AROUND..AROUND + COLUMNS).contains(&column);
        match is_inside {
            true => assert_same(got, exact.get(row - AROUND, column - AROUND).unwrap()),
            false => assert!(got.is_nan(), "row {row}, column {column}: {got}"),
        }
    }
}

#[test]
fn the_layers_of_the_reference_run_as_they_are_written() {
    const SIDE: usize = 150;
    const CELL_OF_THE_REFERENCE: f64 = 20.0;
    let reference = include_str!("../../../docs/reference.md");
    let example = |kind: &str| {
        let kind = format!("kind = \"{kind}\"");
        let blocks = reference.split("```toml\n").skip(1);
        let mut blocks = blocks.map(|block| block.split("```").next().unwrap());
        blocks.find(|block| block.contains(&kind)).unwrap()
    };
    let level = example("groundwater_level");
    let (head, _) = level.split_once("[[layer.op]]").unwrap();
    let pollution = format!("{head}{}", example("groundwater_pollution"));

    let directory = tempfile::tempdir().unwrap();
    let ground = Raster::from_vec(
        SIDE,
        SIDE,
        vec![400.0; SIDE * SIDE],
        CELL_OF_THE_REFERENCE,
        f64::NAN,
    );
    let params = CogParams {
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: 380_000.0,
        origin_y: 5_153_000.0,
        pixel_width: CELL_OF_THE_REFERENCE,
        pixel_height: CELL_OF_THE_REFERENCE,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let mut file = std::fs::File::create(directory.path().join("dem.tif")).unwrap();
    let bands = BandedRaster::new(vec![ground.unwrap()]).unwrap();
    write_cog_bands(&bands, &params, &mut file).unwrap();
    for (text, bands) in [(level, 2), (pollution.as_str(), 1)] {
        std::fs::write(directory.path().join("layers.toml"), text).unwrap();
        let run = std::process::Command::new(env!("CARGO_BIN_EXE_geoplumb"))
            .current_dir(directory.path())
            .args(["run", "layers.toml", "groundwater"])
            .args(["--bbox", "380000,5150000,383000,5153000"])
            .args([
                "--crs",
                "EPSG:32632",
                "--resolution",
                "20",
                "-o",
                "result.tif",
            ])
            .output()
            .unwrap();
        assert!(run.status.success(), "{run:?}");
        assert_eq!(bands_of(&directory.path().join("result.tif")).len(), bands);
    }
}
