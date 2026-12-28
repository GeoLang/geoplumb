use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    ClassName, KnownClasses, OpRasters, RasterOpLimits, RasterOpRefusal, RasterOpRequest,
    RasterOpRun, RasterOpSummary, value_kind_of_input,
};
use projicio_core::{Coord3d, Transform};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat,
    write_cog_bands,
};

const PLENTY: RasterOpLimits = RasterOpLimits {
    memory_bytes: 8 << 30,
    time: Duration::from_secs(900),
};
const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;
const CELL: f64 = 10.0;
const COLUMNS: usize = 300;
const ROWS: usize = 200;

struct Image {
    directory: tempfile::TempDir,
    known: KnownClasses,
}

impl Image {
    fn new(bands: &[&dyn Fn(usize, usize) -> f64]) -> Image {
        let raster = |value: &&dyn Fn(usize, usize) -> f64| {
            let cells = (0..COLUMNS * ROWS)
                .map(|index| value(index % COLUMNS, index / COLUMNS))
                .collect();
            Raster::from_vec(COLUMNS, ROWS, cells, CELL, f64::NAN).unwrap()
        };
        let params = CogParams {
            tile_width: 256,
            tile_height: 256,
            overview_levels: 1,
            geo_keys: GeoKeyDirectory::projected(32632),
            origin_x: WEST,
            origin_y: NORTH,
            pixel_width: CELL,
            pixel_height: CELL,
            compression: Compression::Deflate,
            format: SampleFormat::F32,
            ..CogParams::default()
        };
        let directory = tempfile::tempdir().unwrap();
        let mut file = std::fs::File::create(directory.path().join("image.tif")).unwrap();
        let bands = BandedRaster::new(bands.iter().map(raster).collect()).unwrap();
        write_cog_bands(&bands, &params, &mut file).unwrap();
        Image {
            directory,
            known: KnownClasses::default(),
        }
    }

    fn with_names(mut self, names: &[(f64, &str)]) -> Image {
        self.known.names = names
            .iter()
            .map(|(value, name)| ClassName {
                value: *value,
                name: name.to_string(),
            })
            .collect();
        self
    }

    fn made_from(mut self, examples: Value) -> Image {
        self.known.examples = Some(examples);
        self
    }

    fn open(
        &self,
        request: &RasterOpRequest,
        limits: RasterOpLimits,
    ) -> Result<RasterOpRun, RasterOpRefusal> {
        let kind: ValueKind = value_kind_of_input(&request.op)?;
        let path = self.directory.path().join("image.tif");
        let source = CogSrc::open_file(&path, kind, None).unwrap();
        let rasters = OpRasters::from(Arc::new(source) as Arc<dyn geoplumb::Source>);
        RasterOpRun::open(
            rasters.with_known_classes(self.known.clone()),
            request,
            limits,
        )
    }

    fn refusal(&self, op: Value) -> String {
        match self.open(&request(op), PLENTY) {
            Ok(_) => panic!("not refused"),
            Err(refusal) => refusal.to_string(),
        }
    }

    fn output(&self) -> std::path::PathBuf {
        self.directory.path().join("output")
    }

    async fn failure(&self, op: Value) -> String {
        let run = self.open(&request(op), PLENTY).unwrap();
        run.write(&self.output()).await.unwrap_err()
    }

    async fn run(&self, op: Value) -> RasterOpSummary {
        self.run_request(&request(op)).await
    }

    async fn run_request(&self, request: &RasterOpRequest) -> RasterOpSummary {
        let run = self.open(request, PLENTY).unwrap();
        run.write(&self.output()).await.unwrap()
    }

    fn features(&self) -> Vec<Value> {
        let text = std::fs::read_to_string(self.output()).unwrap();
        let mut layer: Value = serde_json::from_str(&text).unwrap();
        serde_json::from_value(layer["features"].take()).unwrap()
    }
}

fn request(op: Value) -> RasterOpRequest {
    RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    }
}

fn degrees(column: f64, row: f64) -> [f64; 2] {
    let to_degrees = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let place = Coord3d::new(WEST + column * CELL, NORTH - row * CELL, 0.0);
    let place = to_degrees.convert(place).unwrap();
    [place.x, place.y]
}

fn point(class: &str, column: usize, row: usize) -> Value {
    let place = degrees(column as f64 + 0.5, row as f64 + 0.5);
    json!({ "class": class, "geometry": { "type": "Point", "coordinates": place } })
}

// sides a hair inside the cells named, so rounding on the way through degrees adds none
fn area(class: &str, columns: [usize; 2], rows: [usize; 2]) -> Value {
    const INSIDE: f64 = 0.01;
    let (west, east) = (columns[0] as f64 + INSIDE, columns[1] as f64 - INSIDE);
    let (north, south) = (rows[0] as f64 + INSIDE, rows[1] as f64 - INSIDE);
    let ring = [
        (west, north),
        (west, south),
        (east, south),
        (east, north),
        (west, north),
    ];
    let ring = ring.map(|(column, row)| degrees(column, row));
    json!({ "class": class, "geometry": { "type": "Polygon", "coordinates": [ring] } })
}

fn ripple(column: usize, row: usize) -> f64 {
    ((column * 7 + row * 13) % 5) as f64
}

// dark on the left and bright on the right
fn left_and_right(column: usize, row: usize) -> f64 {
    ripple(column, row) + if column < 150 { 20.0 } else { 60.0 }
}

fn cells_of(path: &Path) -> Vec<f64> {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let cells = reader.read_window_bands(0, 0, 0, COLUMNS, ROWS).unwrap();
    cells.bands()[0].data().to_vec()
}

fn two_classes() -> Vec<Value> {
    vec![
        area("water", [10, 20], [10, 20]),
        area("water", [100, 110], [150, 160]),
        area("forest", [160, 170], [10, 20]),
        area("forest", [250, 260], [150, 160]),
    ]
}

#[tokio::test]
async fn examples_with_names_give_a_map_with_their_names() {
    let image = Image::new(&[&left_and_right, &|_, _| 7.0]);
    let op = json!({ "kind": "land_cover", "examples": two_classes() });
    let summary = image.run(op.clone()).await;
    let RasterOpSummary::Classes {
        areas,
        training: Some(training),
        ..
    } = summary
    else {
        panic!("{summary:?}");
    };
    let half = 150.0 * 200.0 * CELL * CELL;
    let found: Vec<_> = areas
        .iter()
        .map(|area| (area.value, area.name.as_deref(), area.square_metres))
        .collect();
    assert_eq!(
        found,
        [(1.0, Some("forest"), half), (2.0, Some("water"), half)]
    );
    let classes: Vec<_> = training
        .classes
        .iter()
        .map(|of| (of.name.as_str(), of.examples, of.samples, of.right_share))
        .collect();
    assert_eq!(
        classes,
        [("forest", 2, 200, Some(1.0)), ("water", 2, 200, Some(1.0)),]
    );
    assert_eq!(training.notes, [""; 0]);
    let written = std::fs::read(image.output()).unwrap();
    let cells = cells_of(&image.output());
    for (index, class) in cells.iter().enumerate() {
        let expected = if index % COLUMNS < 150 { 2.0 } else { 1.0 };
        assert_eq!(*class, expected, "cell {index}");
    }
    image.run(op).await;
    assert_eq!(std::fs::read(image.output()).unwrap(), written);
}

#[tokio::test]
async fn whole_numbers_as_classes_stay_the_codes_of_the_map() {
    let image = Image::new(&[&left_and_right]);
    let examples = [
        area("80", [10, 20], [10, 20]),
        area("10.0", [200, 210], [10, 20]),
    ];
    let summary = image
        .run(json!({ "kind": "land_cover", "examples": examples }))
        .await;
    let RasterOpSummary::Classes { areas, .. } = summary else {
        panic!("{summary:?}");
    };
    let found: Vec<_> = areas.iter().map(|area| (area.value, &area.name)).collect();
    assert_eq!(found, [(10.0, &None), (80.0, &None)]);
}

#[tokio::test]
async fn examples_that_were_not_used_or_say_little_are_named() {
    let with_gap = |column: usize, row: usize| match (column, row) {
        (10..15, 10..20) => f64::NAN,
        _ => left_and_right(column, row),
    };
    let image = Image::new(&[&with_gap]);
    let mut examples = two_classes();
    examples.push(area("forest", [400, 410], [10, 20]));
    examples.push(point("rock", 280, 100));
    let summary = image
        .run(json!({ "kind": "land_cover", "examples": examples }))
        .await;
    let RasterOpSummary::Classes {
        training: Some(training),
        ..
    } = summary
    else {
        panic!("{summary:?}");
    };
    let notes = training.notes.join("\n");
    assert!(
        notes.contains("\"rock\": these examples are not enough"),
        "{notes}"
    );
    assert!(notes.contains("\"rock\": fewer than 10 cells"), "{notes}");
    assert!(notes.contains("1 of 6 examples have no cell"), "{notes}");
    assert!(
        notes.contains("50 cells of the examples have no value"),
        "{notes}"
    );
    let rock = &training.classes[1];
    assert_eq!((rock.name.as_str(), rock.right_share), ("rock", None));
}

#[tokio::test]
async fn examples_that_make_no_map_are_refused() {
    let image = Image::new(&[&left_and_right]);
    let refusal =
        |examples: Value| image.refusal(json!({ "kind": "land_cover", "examples": examples }));
    let one = area("water", [10, 20], [10, 20]);
    let refused = refusal(json!([one, area("water", [30, 40], [10, 20])]));
    assert!(refused.contains("one class"), "{refused}");
    let line = json!({ "class": "road", "geometry": { "type": "LineString", "coordinates": [degrees(1.0, 1.0), degrees(9.0, 9.0)] } });
    let refused = refusal(json!([one, line]));
    assert!(refused.contains("not a line"), "{refused}");
    let refused = refusal(json!([
        area("a", [400, 410], [10, 20]),
        area("b", [420, 430], [10, 20])
    ]));
    assert!(refused.contains("do not touch the raster"), "{refused}");
    let refused = refusal(json!([one, area("  ", [30, 40], [10, 20])]));
    assert!(refused.contains("a shape has no class"), "{refused}");

    let outside = json!([one, area("rock", [400, 410], [10, 20])]);
    let failed = image.failure(json!({ "kind": "land_cover", "examples": outside }));
    let failed = failed.await;
    assert!(
        failed.contains("\"rock\": no cell with a value"),
        "{failed}"
    );
}

#[tokio::test]
async fn only_examples_in_the_chosen_region_are_used() {
    let image = Image::new(&[&left_and_right]);
    let ([west, south], [east, north]) = (degrees(120.0, 100.0), degrees(180.0, 5.0));
    let mut examples = two_classes();
    examples.extend([
        area("water", [125, 135], [30, 40]),
        area("forest", [170, 175], [30, 40]),
    ]);
    let request = RasterOpRequest {
        region: Some([west, south, east, north]),
        ..request(json!({ "kind": "land_cover", "examples": examples }))
    };
    let summary = image.run_request(&request).await;
    let RasterOpSummary::Classes {
        training: Some(training),
        ..
    } = summary
    else {
        panic!("{summary:?}");
    };
    let samples: Vec<u64> = training.classes.iter().map(|of| of.samples).collect();
    assert_eq!(samples, [150, 100], "{training:?}");
}

const NAMES: [(f64, &str); 3] = [(1.0, "forest"), (2.0, "water"), (3.0, "rock")];

// columns 0 to 99 are forest, to 199 water, then rock
fn thirds(column: usize, _: usize) -> f64 {
    (column / 100 + 1) as f64
}

fn checks() -> Vec<Value> {
    vec![
        // 60 cells of forest and 40 of water
        area("forest", [94, 104], [0, 10]),
        area("Water ", [150, 160], [0, 5]),
        // mapped as rock, which no place has
        area("water", [250, 260], [0, 1]),
    ]
}

#[tokio::test]
async fn the_error_table_is_that_of_the_check_places() {
    let map = Image::new(&[&thirds]).with_names(&NAMES);
    let summary = map
        .run(json!({ "kind": "class_accuracy", "checks": checks() }))
        .await;
    let RasterOpSummary::Accuracy {
        right_share,
        kappa,
        cells,
        places,
        classes,
        table,
        notes,
    } = summary
    else {
        panic!("{summary:?}");
    };
    assert_eq!((cells, places), (160, 3));
    assert_eq!(table, [[60, 40, 0], [0, 50, 10], [0, 0, 0]]);
    assert_eq!(right_share, 110.0 / 160.0);
    // forest 100 x 60, water 60 x 90, rock 0 x 10
    let chance = (100.0 * 60.0 + 60.0 * 90.0) / (160.0 * 160.0);
    let expected = (right_share - chance) / (1.0 - chance);
    assert!((kappa.unwrap() - expected).abs() < 1e-12);
    let of_classes: Vec<_> = classes
        .iter()
        .map(|of| (of.name.as_str(), of.precision, of.recall))
        .collect();
    assert_eq!(
        of_classes,
        [
            ("forest", Some(1.0), Some(0.6)),
            ("water", Some(50.0 / 90.0), Some(50.0 / 60.0)),
            ("rock", Some(0.0), None),
        ]
    );
    let notes = notes.join("\n");
    assert!(notes.contains("not known which examples"), "{notes}");
    assert!(notes.contains("160 cells lie in 3 places"), "{notes}");

    let first = &map.features()[0]["properties"];
    assert_eq!(first["class"], "forest");
    assert_eq!(first["on_the_map"], "forest");
    let results = map.features();
    let results = results.iter().map(|of| of["properties"]["result"].as_str());
    let results: Vec<_> = results.map(Option::unwrap).collect();
    assert_eq!(results, ["partly right", "right", "wrong"]);
    assert_eq!(
        (&first["cells"], &first["right_cells"]),
        (&json!(100), &json!(60))
    );
}

#[tokio::test]
async fn cells_of_the_examples_do_not_count_as_checks() {
    let examples = json!([
        area("forest", [94, 100], [0, 10]),
        area("water", [150, 160], [0, 2])
    ]);
    let map = Image::new(&[&thirds])
        .with_names(&NAMES)
        .made_from(examples);
    let summary = map
        .run(json!({ "kind": "class_accuracy", "checks": checks() }))
        .await;
    let RasterOpSummary::Accuracy { table, notes, .. } = summary else {
        panic!("{summary:?}");
    };
    assert_eq!(table, [[0, 40, 0], [0, 30, 10], [0, 0, 0]]);
    let notes = notes.join("\n");
    assert!(
        notes.contains("80 cells of the check places were examples"),
        "{notes}"
    );
    assert!(!notes.contains("not known"), "{notes}");

    let same = json!([area("water", [150, 160], [0, 2])]);
    let failed = map.failure(json!({ "kind": "class_accuracy", "checks": same }));
    let failed = failed.await;
    assert!(failed.contains("all check places are examples"), "{failed}");
}

#[tokio::test]
async fn check_places_with_other_classes_are_refused() {
    let map = Image::new(&[&thirds]);
    let checks = json!([area("Wald", [0, 10], [0, 10])]);
    let failed = map.failure(json!({ "kind": "class_accuracy", "checks": checks }));
    let failed = failed.await;
    assert!(
        failed.contains("The map has \"1\", the check places have \"Wald\""),
        "{failed}"
    );
    let numbered = json!([area("1", [0, 10], [0, 10])]);
    let summary = map
        .run(json!({ "kind": "class_accuracy", "checks": numbered }))
        .await;
    let RasterOpSummary::Accuracy {
        right_share, kappa, ..
    } = summary
    else {
        panic!("{summary:?}");
    };
    assert_eq!((right_share, kappa), (1.0, None));
}

#[tokio::test]
async fn a_cleaned_map_and_its_outlines_keep_the_names() {
    let map = Image::new(&[&thirds]).with_names(&NAMES);
    let summary = map.run(json!({ "kind": "sieve", "threshold": 5 })).await;
    let RasterOpSummary::Classes { areas, .. } = summary else {
        panic!("{summary:?}");
    };
    let names: Vec<_> = areas.iter().map(|area| area.name.as_deref()).collect();
    assert_eq!(names, [Some("forest"), Some("water"), Some("rock")]);
    map.run(json!({ "kind": "polygonize" })).await;
    let features = map.features();
    let named = features.iter().map(|of| &of["properties"]["name"]);
    let mut named: Vec<&str> = named.map(|name| name.as_str().unwrap()).collect();
    named.sort_unstable();
    assert_eq!(named, ["forest", "rock", "water"]);
}

// four fields of 150 x 100 cells
fn fields(column: usize, row: usize) -> f64 {
    let field = column / 150 + 2 * (row / 100);
    [20.0, 60.0, 61.0 + 40.0, 21.0 + 120.0][field] + ripple(column, row) / 10.0
}

#[tokio::test]
async fn each_field_is_an_object_with_its_mean() {
    let image = Image::new(&[&fields]);
    let op = json!({ "kind": "objects", "range": 10.0, "smallest": 20 });
    let summary = image.run(op).await;
    let RasterOpSummary::Objects { count: 4, .. } = summary else {
        panic!("{summary:?}");
    };
    let features = image.features();
    let mut means = Vec::new();
    for feature in &features {
        let properties = &feature["properties"];
        assert_eq!(properties["cells"], 15000);
        assert_eq!(properties["square_metres"], 1.5e6);
        means.push(properties["mean_b1"].as_f64().unwrap());
    }
    means.sort_by(f64::total_cmp);
    // ripple has a mean of 2 over whole rows
    for (mean, expected) in means.iter().zip([20.2, 60.2, 101.2, 141.2]) {
        assert!((mean - expected).abs() < 1e-3, "{means:?}");
    }
}

#[tokio::test]
async fn objects_get_the_class_of_the_examples_like_them() {
    let stripes = |column: usize, row: usize| {
        let bright = (column / 30) % 2 == 1;
        ripple(column, row) / 10.0 + if bright { 80.0 } else { 20.0 }
    };
    let image = Image::new(&[&stripes]);
    let examples = [
        point("roof", 45, 50),
        point("roof", 105, 50),
        area("grass", [0, 30], [0, 150]),
        // inside one object, where it is a small part
        area("grass", [70, 74], [50, 54]),
        // both on one object
        point("grass", 135, 50),
        point("roof", 136, 60),
    ];
    let op = json!({ "kind": "objects", "range": 10.0, "smallest": 20, "examples": examples });
    let summary = image.run(op).await;
    let RasterOpSummary::Objects {
        count: 10,
        areas,
        training: Some(training),
    } = summary
    else {
        panic!("{summary:?}");
    };
    let half = 150.0 * 200.0 * CELL * CELL;
    let found: Vec<_> = areas
        .iter()
        .map(|area| (area.name.as_deref().unwrap(), area.square_metres))
        .collect();
    assert_eq!(found, [("grass", half), ("roof", half)]);
    let samples: Vec<u64> = training.classes.iter().map(|of| of.samples).collect();
    assert_eq!(samples, [2, 2]);
    let notes = training.notes.join("\n");
    assert!(
        notes.contains("1 object that examples of two classes"),
        "{notes}"
    );
    for feature in image.features() {
        let properties = &feature["properties"];
        let bright = properties["mean_b1"].as_f64().unwrap() > 50.0;
        assert_eq!(properties["class"], if bright { "roof" } else { "grass" });
    }
}

#[test]
fn a_map_that_takes_too_long_is_refused_with_a_cell_size_that_fits() {
    let image = Image::new(&[&left_and_right]);
    let op = json!({ "kind": "land_cover", "examples": two_classes() });
    let run = image.open(&request(op.clone()), PLENTY).unwrap();
    let limits = RasterOpLimits {
        time: run.estimated_time().mul_f64(0.99),
        ..PLENTY
    };
    let Err(RasterOpRefusal::TooLarge {
        finest_cell_size_metres: Some(cell_size),
        ..
    }) = image.open(&request(op.clone()), limits)
    else {
        panic!("not refused with a cell size");
    };
    let coarser = RasterOpRequest {
        cell_size_metres: Some(cell_size),
        ..request(op)
    };
    assert!(cell_size > CELL && image.open(&coarser, limits).is_ok());
}
