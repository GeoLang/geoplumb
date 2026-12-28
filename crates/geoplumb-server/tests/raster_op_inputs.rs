use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use geoplumb::Source;
use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    OpRasters, OtherSource, RasterOpLimits, RasterOpRefusal, RasterOpRequest, RasterOpRun,
    RasterOpSummary, other_rasters_of_op,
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

#[derive(Clone, Copy)]
struct Placed {
    epsg: u16,
    west: f64,
    north: f64,
    cell: f64,
    columns: usize,
    rows: usize,
}

const SITE: Placed = Placed {
    epsg: 32632,
    west: WEST,
    north: NORTH,
    cell: 10.0,
    columns: 300,
    rows: 200,
};

fn write_bands(path: &Path, placed: &Placed, bands: &[&dyn Fn(usize, usize) -> f64]) {
    let raster = |value: &&dyn Fn(usize, usize) -> f64| {
        let cells = (0..placed.columns * placed.rows)
            .map(|index| value(index % placed.columns, index / placed.columns))
            .collect();
        Raster::from_vec(placed.columns, placed.rows, cells, placed.cell, f64::NAN).unwrap()
    };
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 1,
        geo_keys: match placed.epsg {
            4326 => GeoKeyDirectory::geographic(4326),
            code => GeoKeyDirectory::projected(code),
        },
        origin_x: placed.west,
        origin_y: placed.north,
        pixel_width: placed.cell,
        pixel_height: placed.cell,
        compression: Compression::Deflate,
        format: SampleFormat::F32,
        ..CogParams::default()
    };
    let bands = BandedRaster::new(bands.iter().map(raster).collect()).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

struct Files {
    directory: tempfile::TempDir,
    opened: HashMap<String, Arc<dyn Source>>,
}

impl Files {
    fn new() -> Files {
        Files {
            directory: tempfile::tempdir().unwrap(),
            opened: HashMap::new(),
        }
    }

    fn write(
        mut self,
        name: &str,
        placed: &Placed,
        bands: &[&dyn Fn(usize, usize) -> f64],
    ) -> Files {
        let path = self.directory.path().join(format!("{name}.tif"));
        write_bands(&path, placed, bands);
        let source = CogSrc::open_file(&path, ValueKind::Continuous, None).unwrap();
        self.opened.insert(name.to_string(), Arc::new(source));
        self
    }

    fn write_classes(
        mut self,
        name: &str,
        placed: &Placed,
        code: &dyn Fn(usize, usize) -> f64,
    ) -> Files {
        let path = self.directory.path().join(format!("{name}.tif"));
        write_bands(&path, placed, &[code]);
        let source = CogSrc::open_file(&path, ValueKind::Categorical, None).unwrap();
        self.opened.insert(name.to_string(), Arc::new(source));
        self
    }

    fn open(
        &self,
        input: &str,
        request: &RasterOpRequest,
        limits: RasterOpLimits,
    ) -> Result<RasterOpRun, RasterOpRefusal> {
        let others = other_rasters_of_op(&request.op)?
            .into_iter()
            .map(|needed| {
                let path = self.directory.path().join(format!("{}.tif", needed.id));
                let source = CogSrc::open_file(&path, needed.value_kind, None).unwrap();
                let other = OtherSource {
                    source: Arc::new(source),
                    metres_per_height_unit: None,
                };
                (needed.id, other)
            })
            .collect();
        let rasters = OpRasters::new(Arc::clone(&self.opened[input]), others);
        RasterOpRun::open(rasters, request, limits)
    }

    fn refusal(&self, input: &str, op: Value) -> String {
        match self.open(input, &request(op), PLENTY) {
            Ok(_) => panic!("not refused"),
            Err(refusal) => refusal.to_string(),
        }
    }

    async fn run(&self, input: &str, op: Value) -> (Raster, RasterOpSummary) {
        self.run_request(input, &request(op)).await
    }

    async fn run_request(
        &self,
        input: &str,
        request: &RasterOpRequest,
    ) -> (Raster, RasterOpSummary) {
        let run = self
            .open(input, request, PLENTY)
            .unwrap_or_else(|refusal| panic!("{refusal}"));
        let path = self.directory.path().join("result");
        let summary = run.write(&path).await.unwrap();
        (first_band(&path), summary)
    }
}

fn all_bands(path: &Path) -> Vec<Raster> {
    let reader = CogReader::open(std::fs::File::open(path).unwrap()).unwrap();
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    let window = reader.read_window_bands(0, 0, 0, width, height).unwrap();
    window.bands().to_vec()
}

fn first_band(path: &Path) -> Raster {
    all_bands(path).swap_remove(0)
}

fn request(op: Value) -> RasterOpRequest {
    RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    }
}

fn converted(from: &str, to: &str, x: f64, y: f64) -> [f64; 2] {
    let transform = Transform::new(from, to).unwrap();
    let point = transform.convert(Coord3d::new(x, y, 0.0)).unwrap();
    [point.x, point.y]
}

fn lon_lat(column: f64, row: f64) -> [f64; 2] {
    let (x, y) = (WEST + column * SITE.cell, NORTH - row * SITE.cell);
    converted("EPSG:32632", "EPSG:4326", x, y)
}

fn assert_close(found: f64, expected: f64, tolerance: f64) {
    assert!((found - expected).abs() <= tolerance, "{found} {expected}");
}

fn valid_cells(raster: &Raster) -> usize {
    raster.data().iter().filter(|value| !value.is_nan()).count()
}

fn ground(column: usize, row: usize) -> f64 {
    500.0 + 0.25 * column as f64 + 0.5 * row as f64
}

#[tokio::test]
async fn two_rasters_are_combined_cell_by_cell() {
    let second = |column: usize, _: usize| match column {
        0 => f64::NAN,
        1 => 0.0,
        _ => column as f64,
    };
    let files = Files::new()
        .write("first", &SITE, &[&ground])
        .write("second", &SITE, &[&second]);
    type OfTwo = fn(f64, f64) -> f64;
    let expected: [(&str, OfTwo); 6] = [
        ("add", |a, b| a + b),
        ("subtract", |a, b| a - b),
        ("multiply", |a, b| a * b),
        ("divide", |a, b| a / b),
        ("min", f64::min),
        ("max", f64::max),
    ];
    for (op, of) in expected {
        let (result, _) = files
            .run(
                "first",
                json!({ "kind": "combine", "other": "second", "op": op }),
            )
            .await;
        assert_eq!((result.width(), result.height()), (300, 200));
        assert!(result.get(7, 0).unwrap().is_nan(), "{op}");
        assert_eq!(result.get(7, 1).unwrap().is_nan(), op == "divide");
        for (row, column) in [(0, 2), (199, 299), (57, 256)] {
            let value = of(ground(column, row), column as f64);
            assert_eq!(result.get(row, column).unwrap(), value, "{op}");
        }
    }
}

// utm lengths are 0.9996 (1 + d² / 2 r²) of those on the ground, d = 98.5 km from the middle of the zone and r = 6380 km
const GROUND: f64 = 1.000_562;
const CHANGES: [f64; 4] = [2.0, -1.0, 0.05, 0.0];

fn later(column: usize, row: usize) -> f64 {
    let change = match column {
        0..100 => CHANGES[0],
        100..150 => CHANGES[1],
        150..200 => CHANGES[2],
        _ => CHANGES[3],
    };
    // whole numbers and halves are exact in the f32 cells of the file
    1000.0 + (column + row) as f64 + change
}

fn earlier(column: usize, row: usize) -> f64 {
    1000.0 + (column + row) as f64
}

fn height_change(settings: Value) -> Value {
    let mut op = json!({ "kind": "height_change", "earlier": "earlier" });
    op.as_object_mut()
        .unwrap()
        .extend(settings.as_object().unwrap().clone());
    op
}

#[tokio::test]
async fn the_change_of_a_survey_has_cut_fill_and_net_volumes() {
    let files = Files::new()
        .write("later", &SITE, &[&later])
        .write("earlier", &SITE, &[&earlier]);
    let (change, summary) = files
        .run("later", height_change(json!({ "error_limit": 0.1 })))
        .await;
    assert_eq!(change.get(10, 50).unwrap(), 2.0);
    assert_eq!(change.get(10, 120).unwrap(), -1.0);
    assert_eq!(change.get(10, 170).unwrap(), 0.0);
    let summary = summary_of(&summary);
    for (name, on_the_grid) in [
        ("cut_cubic_metres", 1e6),
        ("fill_cubic_metres", 4e6),
        ("net_cubic_metres", 3e6),
        ("lowered_square_metres", 1e6),
        ("raised_square_metres", 2e6),
        ("unchanged_square_metres", 3e6),
    ] {
        assert_close(summary[name].as_f64().unwrap(), on_the_grid * GROUND, 100.0);
    }
    assert_eq!(
        (&summary["lowest"], &summary["highest"]),
        (&json!(-1.0), &json!(2.0))
    );

    let (_, summary) = files
        .run("later", height_change(json!({ "error_limit": 1.0 })))
        .await;
    let cut = summary_of(&summary)["cut_cubic_metres"].as_f64().unwrap();
    assert_close(cut, 1e6 * GROUND, 100.0);
    let (_, summary) = files
        .run("later", height_change(json!({ "error_limit": 1.001 })))
        .await;
    assert_eq!(summary_of(&summary)["cut_cubic_metres"], 0.0);
    let (_, summary) = files.run("later", height_change(json!({}))).await;
    // f32 heights of 1000 m are rounded to 0.06 mm
    let fill = summary_of(&summary)["fill_cubic_metres"].as_f64().unwrap();
    assert_close(fill, (4e6 + 1e6 * 0.05) * GROUND, 200.0);
}

fn summary_of(summary: &RasterOpSummary) -> Value {
    serde_json::to_value(summary).unwrap()
}

#[tokio::test]
async fn each_survey_has_its_own_height_unit() {
    let in_feet = |column: usize, row: usize| earlier(column, row) / 0.3048;
    let files = Files::new()
        .write("later", &SITE, &[&later])
        .write("earlier", &SITE, &[&in_feet]);
    let op = height_change(json!({ "error_limit": 0.1, "earlier_unit": "feet" }));
    let (_, summary) = files.run("later", op).await;
    let summary = summary_of(&summary);
    assert_close(
        summary["net_cubic_metres"].as_f64().unwrap(),
        3e6 * GROUND,
        2e3,
    );
}

#[tokio::test]
async fn a_survey_in_other_cells_and_another_crs_is_put_on_the_cells_of_the_first() {
    // the same plane at every place, in cells of 3 m that start elsewhere
    let plane = |x: f64, y: f64| 600.0 + (x - WEST) / 100.0 + (NORTH - y) / 50.0;
    let fine = Placed {
        west: WEST - 500.0,
        north: NORTH + 201.0,
        cell: 3.0,
        columns: 700,
        rows: 500,
        ..SITE
    };
    let [west, north] = converted("EPSG:32632", "EPSG:4326", WEST - 900.0, NORTH + 900.0);
    let degrees = Placed {
        epsg: 4326,
        west,
        north,
        cell: 0.0002,
        columns: 200,
        rows: 100,
    };
    let to_utm = Transform::new("EPSG:4326", "EPSG:32632").unwrap();
    let of_site = |column: usize, row: usize| {
        plane(
            WEST + (column as f64 + 0.5) * 10.0,
            NORTH - (row as f64 + 0.5) * 10.0,
        ) + 1.5
    };
    let of_fine = |column: usize, row: usize| {
        plane(
            fine.west + (column as f64 + 0.5) * 3.0,
            fine.north - (row as f64 + 0.5) * 3.0,
        )
    };
    let of_degrees = |column: usize, row: usize| {
        let longitude = west + (column as f64 + 0.5) * degrees.cell;
        let latitude = north - (row as f64 + 0.5) * degrees.cell;
        let point = to_utm.convert(Coord3d::new(longitude, latitude, 0.0));
        let point = point.unwrap();
        plane(point.x, point.y)
    };
    for (placed, earlier) in [
        (&fine, &of_fine as &dyn Fn(usize, usize) -> f64),
        (&degrees, &of_degrees),
    ] {
        let files =
            Files::new()
                .write("later", &SITE, &[&of_site])
                .write("earlier", placed, &[earlier]);
        let (change, _) = files.run("later", height_change(json!({}))).await;
        // the earlier one ends inside the site
        assert!(change.width() < SITE.columns && change.height() < SITE.rows);
        let inside = |index: &usize| {
            let (column, row) = (index % change.width(), index / change.width());
            // cells at the edge of the earlier one get its nearest height
            let margin = 8;
            (margin..change.width() - margin).contains(&column)
                && (margin..change.height() - margin).contains(&row)
        };
        let mut compared = 0;
        for index in (0..change.data().len()).filter(inside) {
            let value = change.data()[index];
            if !value.is_nan() {
                assert_close(value, 1.5, 0.001);
                compared += 1;
            }
        }
        assert!(compared > 10_000, "{compared}");
    }
}

#[test]
fn rasters_that_do_not_fit_together_are_refused() {
    let elsewhere = Placed {
        west: WEST + 90_000.0,
        ..SITE
    };
    let files = Files::new()
        .write("first", &SITE, &[&ground])
        .write("elsewhere", &elsewhere, &[&ground])
        .write("two", &SITE, &[&ground, &ground]);
    let combine = |other: Value| json!({ "kind": "combine", "other": other, "op": "add" });
    let refused = |op: Value| files.refusal("first", op);
    assert!(refused(combine(json!("elsewhere"))).contains("any common ground"));
    assert!(refused(combine(json!("two"))).contains("1 bands and the other one 2"));
    assert!(refused(combine(json!(["two"]))).contains("invalid type"));
    assert!(refused(combine(json!({ "path": "/etc/passwd" }))).contains("is not the id"));
    assert!(refused(json!({ "kind": "combine", "op": "add" })).contains("missing field"));
}

#[test]
fn the_second_raster_counts_in_the_memory_and_the_time() {
    let large = Placed {
        columns: 1200,
        rows: 1000,
        ..SITE
    };
    let files = Files::new()
        .write("first", &large, &[&ground])
        .write("second", &large, &[&ground]);
    let opened = |op: Value| files.open("first", &request(op), PLENTY).unwrap();
    let alone = opened(json!({ "kind": "apply_constant", "op": "add", "constant": 1 }));
    let both = opened(json!({ "kind": "combine", "other": "second", "op": "add" }));
    assert!(both.memory_bytes() > alone.memory_bytes() + (30 << 20));
    assert!(both.estimated_time() > alone.estimated_time());

    let mut request = request(json!({ "kind": "combine", "other": "second", "op": "add" }));
    let limits = RasterOpLimits {
        time: both.estimated_time() * 3 / 4,
        ..PLENTY
    };
    let refusal = files.open("first", &request, limits).err().unwrap();
    let RasterOpRefusal::TooLarge {
        finest_cell_size_metres: Some(cell_size),
        ..
    } = refusal
    else {
        panic!("{refusal}");
    };
    request.cell_size_metres = Some(cell_size);
    assert!(files.open("first", &request, limits).is_ok());
}

// corners as columns and rows of the site
fn ring(corners: &[(f64, f64)]) -> Vec<[f64; 2]> {
    let mut ring: Vec<[f64; 2]> = corners.iter().map(|&(c, r)| lon_lat(c, r)).collect();
    ring.push(ring[0]);
    ring
}

fn square(from: (f64, f64), to: (f64, f64)) -> Vec<[f64; 2]> {
    ring(&[from, (to.0, from.1), to, (from.0, to.1)])
}

#[tokio::test]
async fn a_raster_is_cut_to_polygons_with_holes() {
    let files = Files::new().write("first", &SITE, &[&ground]);
    let outline = json!([
        [
            square((10.2, 20.2), (60.2, 70.2)),
            square((20.2, 30.2), (30.2, 40.2))
        ],
        [square((100.2, 20.2), (110.2, 30.2))],
    ]);
    let (cut, _) = files
        .run(
            "first",
            json!({ "kind": "clip_to_outline", "outline": outline }),
        )
        .await;
    // from cell 10 to cell 110 and from row 20 to row 70, both with a part inside
    assert_eq!((cut.width(), cut.height()), (101, 51));
    assert_eq!(valid_cells(&cut), 50 * 50 - 10 * 10 + 10 * 10);
    assert_eq!(cut.get(0, 0).unwrap(), ground(10, 20));
    assert_eq!(cut.get(9, 99).unwrap(), ground(109, 29));
    assert!(cut.get(15, 15).unwrap().is_nan());
    assert!(cut.get(0, 70).unwrap().is_nan());
}

#[tokio::test]
async fn an_outline_with_many_corners_in_a_cell_keeps_its_shape() {
    let files = Files::new().write("first", &SITE, &[&ground]);
    let (centre, radius) = ((150.0, 100.0), 80.0);
    let circle: Vec<(f64, f64)> = (0..20_000)
        .map(|index| {
            let angle = index as f64 / 20_000.0 * std::f64::consts::TAU;
            (
                centre.0 + radius * angle.cos(),
                centre.1 + radius * angle.sin(),
            )
        })
        .collect();
    let outline = json!([[ring(&circle)]]);
    let (cut, _) = files
        .run(
            "first",
            json!({ "kind": "clip_to_outline", "outline": outline }),
        )
        .await;
    let inside = (0..SITE.columns * SITE.rows)
        .filter(|index| {
            let column = (index % SITE.columns) as f64 + 0.5;
            let row = (index / SITE.columns) as f64 + 0.5;
            (column - centre.0).hypot(row - centre.1) < radius
        })
        .count();
    assert_eq!(valid_cells(&cut), inside);
}

#[test]
fn an_outline_that_is_no_outline_is_refused() {
    let files = Files::new().write("first", &SITE, &[&ground]);
    let refused = |outline: Value| {
        files.refusal(
            "first",
            json!({ "kind": "clip_to_outline", "outline": outline }),
        )
    };
    assert!(refused(json!([])).contains("the least is 1"));
    assert!(refused(json!([[]])).contains("no ring"));
    assert!(refused(json!([[[[7.0, 46.0], [7.1, 46.0], [7.0, 46.0]]]])).contains("four positions"));
    let far = json!([[[[7.0, 6.0], [7.1, 6.0], [7.1, 6.1], [7.0, 6.0]]]]);
    assert!(refused(far).contains("does not touch"));
    let metres = json!([[[[4e5, 5e6], [4.1e5, 5e6], [4e5, 5.1e6], [4e5, 5e6]]]]);
    assert!(refused(metres).contains("is not a longitude"));
    let long: Vec<(f64, f64)> = (0..100_001)
        .map(|index| (index as f64 / 1e3, 1.0))
        .collect();
    assert!(refused(json!([[ring(&long)]])).contains("the most is 100000"));
}

#[tokio::test]
async fn windows_have_seven_statistics_and_two_shapes() {
    let square_numbers = |column: usize, row: usize| ((column * column + row) % 97) as f64;
    let files = Files::new().write("first", &SITE, &[&square_numbers]);
    let (column, row, radius) = (150usize, 100usize, 2usize);
    for shape in ["square", "circle"] {
        let mut values: Vec<f64> = (0..25)
            .map(|index| (index % 5, index / 5))
            .filter(|&(x, y): &(usize, usize)| {
                let distance = x.abs_diff(radius).pow(2) + y.abs_diff(radius).pow(2);
                shape == "square" || distance <= radius * radius
            })
            .map(|(x, y)| square_numbers(column + x - radius, row + y - radius))
            .collect();
        assert_eq!(values.len(), if shape == "square" { 25 } else { 13 });
        values.sort_by(f64::total_cmp);
        let (count, sum) = (values.len() as f64, values.iter().sum::<f64>());
        let squares: f64 = values.iter().map(|v| (v - sum / count).powi(2)).sum();
        for (statistic, expected) in [
            ("mean", sum / count),
            ("median", values[values.len() / 2]),
            ("min", values[0]),
            ("max", values[values.len() - 1]),
            ("sum", sum),
            ("range", values[values.len() - 1] - values[0]),
            ("standard_deviation", (squares / count).sqrt()),
        ] {
            let op = json!({ "kind": "focal", "op": statistic, "radius": radius, "shape": shape });
            let (result, _) = files.run("first", op).await;
            assert_close(result.get(row, column).unwrap(), expected, 1e-9);
        }
    }
}

#[tokio::test]
async fn a_lone_cell_gets_the_most_common_class_around_it() {
    let classes = |column: usize, row: usize| match (column, row) {
        (50, 50) => 7.0,
        (0..150, _) => 1.0,
        _ => 4.0,
    };
    let files = Files::new().write_classes("classes", &SITE, &classes);
    let op = json!({ "kind": "most_common_class", "radius": 1 });
    let (result, summary) = files.run("classes", op).await;
    assert_eq!(result.get(50, 50).unwrap(), 1.0);
    let areas = [1.0, 4.0].map(|value| json!({ "value": value, "square_metres": 3e6 }));
    assert_eq!(summary_of(&summary)["areas"], json!(areas));
}

#[tokio::test]
async fn a_dammed_valley_is_filled_or_cut_open() {
    // a slope to the east with a dam 5 m high in column 100, open at no side
    let valley = |column: usize, row: usize| {
        let wall = (row as f64 - 100.0).abs();
        let dam = if column == 100 { 5.0 } else { 0.0 };
        500.0 - 0.25 * column as f64 + wall + dam
    };
    let files = Files::new().write("dem", &SITE, &[&valley]);
    let corrected = |method: &str| json!({ "kind": "remove_depressions", "method": method });
    let (filled, _) = files.run("dem", corrected("fill")).await;
    let (cut, _) = files.run("dem", corrected("breach")).await;
    // the dam is at 480 on the valley floor, and the ground behind it at 475.25
    assert_close(filled.get(100, 99).unwrap(), 480.0, 0.01);
    assert_close(filled.get(100, 100).unwrap(), 480.0, 0.01);
    // a cut starts at the lowest cell above the hollow, 475.5 here
    assert_close(cut.get(100, 99).unwrap(), 475.5, 0.01);
    assert_close(cut.get(100, 100).unwrap(), 475.5, 0.01);
    for (dem, name) in [(&filled, "filled"), (&cut, "cut")] {
        let height = |row: usize, column: usize| dem.get(row, column).unwrap();
        for row in 1..SITE.rows - 1 {
            for column in 1..SITE.columns - 1 {
                let around = (0..9).filter(|index| *index != 4);
                let has_an_outflow = around
                    .map(|index| height(row + index / 3 - 1, column + index % 3 - 1))
                    .any(|lower| lower < height(row, column));
                assert!(has_an_outflow, "{name} {row} {column}");
            }
        }
    }
}

#[tokio::test]
async fn a_raster_gets_another_coordinate_system_and_cell_size() {
    let files = Files::new().write("dem", &SITE, &[&ground]).write_classes(
        "classes",
        &SITE,
        &|column, _| if column < 150 { 1.0 } else { 40.0 },
    );
    let into = |epsg: u32, cell_size: f64, resampling: &str| json!({ "kind": "reproject", "epsg": epsg, "cell_size": cell_size, "resampling": resampling });
    let run = files.open("dem", &request(into(4326, 0.0001, "bilinear")), PLENTY);
    let run = run.unwrap_or_else(|refusal| panic!("{refusal}"));
    let (grid, crs) = (*run.grid(), run.crs().epsg());
    assert_eq!((crs, grid.pixel_size), (Some(4326), 0.0001));
    let (degrees, _) = files.run("dem", into(4326, 0.0001, "bilinear")).await;
    let to_utm = Transform::new("EPSG:4326", "EPSG:32632").unwrap();
    for (row, column) in [(60, 40), (90, 200), (120, 350)] {
        let longitude = grid.origin_x + (column as f64 + 0.5) * grid.pixel_size;
        let latitude = grid.origin_y - (row as f64 + 0.5) * grid.pixel_size;
        let place = to_utm.convert(Coord3d::new(longitude, latitude, 0.0));
        let place = place.unwrap();
        let expected =
            500.0 + 0.25 * ((place.x - WEST) / 10.0 - 0.5) + 0.5 * ((NORTH - place.y) / 10.0 - 0.5);
        assert_close(degrees.get(row, column).unwrap(), expected, 0.001);
    }

    let (coarse, _) = files.run("dem", into(32632, 20.0, "average")).await;
    assert_eq!((coarse.width(), coarse.height()), (150, 100));
    let of_four = [(74, 34), (75, 34), (74, 35), (75, 35)].map(|(c, r)| ground(c, r));
    assert_close(
        coarse.get(17, 37).unwrap(),
        of_four.iter().sum::<f64>() / 4.0,
        1e-4,
    );

    let (codes, summary) = files.run("classes", into(32632, 40.0, "most_common")).await;
    assert_eq!(codes.width(), 75);
    let found: Vec<f64> = summary_of(&summary)["areas"]
        .as_array()
        .unwrap()
        .iter()
        .map(|area| area["value"].as_f64().unwrap())
        .collect();
    assert_eq!(found, [1.0, 40.0]);

    let refused = |op: Value| files.refusal("dem", op);
    assert!(refused(json!({ "kind": "reproject", "epsg": 5773 })).contains("no horizontal crs"));
    assert!(refused(json!({ "kind": "reproject", "epsg": 1 })).contains("1"));
    let in_metres = RasterOpRequest {
        cell_size_metres: Some(5.0),
        ..request(into(4326, 0.0001, "bilinear"))
    };
    let refusal = files.open("dem", &in_metres, PLENTY).err().unwrap();
    assert!(refusal.to_string().contains("in its settings"));
}

#[tokio::test]
async fn bands_of_several_rasters_are_in_one() {
    let twice = |column: usize, row: usize| 2.0 * ground(column, row);
    let thrice = |column: usize, row: usize| 3.0 * ground(column, row);
    let files =
        Files::new()
            .write("red", &SITE, &[&ground])
            .write("others", &SITE, &[&twice, &thrice]);
    let op = json!({ "kind": "stack_bands", "others": ["others", "red"] });
    files.run("red", op).await;
    let bands = all_bands(&files.directory.path().join("result"));
    let at_a_place: Vec<f64> = bands
        .iter()
        .map(|band| band.get(77, 201).unwrap())
        .collect();
    assert_eq!(
        at_a_place,
        [1.0, 2.0, 3.0, 1.0].map(|times| times * ground(201, 77))
    );
}

#[tokio::test]
async fn sheets_side_by_side_are_one_raster() {
    let east = Placed {
        west: WEST + 2500.0,
        north: NORTH - 100.0,
        ..SITE
    };
    let files = Files::new().write("west", &SITE, &[&|_, _| 1.0]).write(
        "east",
        &east,
        &[&|column, _| 2.0 + column as f64],
    );
    let op = json!({ "kind": "mosaic", "others": ["east"] });
    let (joined, _) = files.run("west", op).await;
    assert_eq!((joined.width(), joined.height()), (550, 210));
    assert_eq!(joined.get(50, 299).unwrap(), 1.0);
    assert_eq!(joined.get(50, 300).unwrap(), 2.0 + 50.0);
    assert_eq!(joined.get(205, 250).unwrap(), 2.0);
    assert!(joined.get(5, 400).unwrap().is_nan());
    assert!(joined.get(205, 100).unwrap().is_nan());

    let two_bands =
        Files::new()
            .write("west", &SITE, &[&ground])
            .write("east", &east, &[&ground, &ground]);
    let refusal = two_bands.refusal("west", json!({ "kind": "mosaic", "others": ["east"] }));
    assert!(refusal.contains("the same bands everywhere"), "{refusal}");
}

#[tokio::test]
async fn shapes_with_numbers_become_cells() {
    let files = Files::new().write("first", &SITE, &[&ground]);
    let zone = json!({ "type": "Polygon", "coordinates": [square((10.2, 20.2), (60.2, 70.2))] });
    let well = json!({ "type": "Point", "coordinates": lon_lat(30.5, 40.5) });
    let op = |features: Value| json!({ "kind": "rasterize", "features": features });
    let features = json!([{ "value": 3.5, "geometry": zone }, { "value": 9, "geometry": well }]);
    let (burned, summary) = files.run("first", op(features)).await;
    assert_eq!((burned.width(), burned.height()), (300, 200));
    assert_eq!(burned.get(40, 30).unwrap(), 9.0);
    assert_eq!(burned.get(40, 31).unwrap(), 3.5);
    assert_eq!(valid_cells(&burned), 2500);
    let areas = json!([
        { "value": 3.5, "square_metres": 249_900.0 },
        { "value": 9.0, "square_metres": 100.0 },
    ]);
    assert_eq!(summary_of(&summary)["areas"], areas);

    let far = json!({ "type": "Point", "coordinates": [7.0, 6.0] });
    let refusal = files.refusal("first", op(json!([{ "value": 1, "geometry": far }])));
    assert!(refusal.contains("do not touch"), "{refusal}");
    let nothing = json!([{ "value": 1, "geometry": { "type": "Circle" } }]);
    assert!(files.refusal("first", op(nothing)).contains("rasterize"));
}

#[tokio::test]
async fn each_class_has_the_statistics_of_the_other_raster() {
    // class 1 has the values 0 and 4 as often, class 2 has 10, and class 3 has none
    let measured = |column: usize, row: usize| match column {
        0..100 => (row % 2) as f64 * 4.0,
        100..200 => 10.0,
        _ => f64::NAN,
    };
    let classes = |column: usize, _: usize| (column / 100 + 1) as f64;
    let files = Files::new()
        .write("measured", &SITE, &[&measured])
        .write_classes("classes", &SITE, &classes);
    let op = |statistic: &str| json!({ "kind": "class_statistics", "classes": "classes", "statistic": statistic });
    let (painted, summary) = files.run("measured", op("mean")).await;
    assert_close(painted.get(3, 50).unwrap(), 2.0, 1e-9);
    assert_eq!(painted.get(3, 150).unwrap(), 10.0);
    assert!(painted.get(3, 250).unwrap().is_nan());
    let RasterOpSummary::ClassStatistics { classes } = summary else {
        panic!("{summary:?}");
    };
    // class, square metres, mean, lowest, highest, standard deviation and sum
    let expected = [
        [1.0, 2e6, 2.0, 0.0, 4.0, 2.0, 40_000.0],
        [2.0, 2e6, 10.0, 10.0, 10.0, 0.0, 200_000.0],
    ];
    assert_eq!(classes.len(), expected.len());
    for (class, expected) in classes.iter().zip(expected) {
        let found = [
            class.value,
            class.square_metres,
            class.mean,
            class.lowest,
            class.highest,
            class.standard_deviation,
            class.sum,
        ];
        for (found, expected) in found.into_iter().zip(expected) {
            assert_close(found, expected, 1e-6);
        }
    }
    let (painted, _) = files.run("measured", op("max")).await;
    assert_eq!(painted.get(3, 50).unwrap(), 4.0);
}

#[tokio::test]
async fn a_colour_image_gets_the_detail_of_the_fine_band() {
    let coarse = Placed {
        cell: 40.0,
        columns: 75,
        rows: 50,
        ..SITE
    };
    // one bright cell in an even band
    let fine = |column: usize, row: usize| {
        if (column, row) == (150, 100) {
            200.0
        } else {
            100.0
        }
    };
    let files = Files::new().write("fine", &SITE, &[&fine]).write(
        "colours",
        &coarse,
        &[&|_, _| 30.0, &|_, _| 60.0],
    );
    let op = json!({ "kind": "pansharpen", "colours": "colours" });
    files.run("fine", op.clone()).await;
    let bands = all_bands(&files.directory.path().join("result"));
    // the mean of the 19 x 19 cells around it is 100 and 100 / 361
    let mean = 100.0 + 100.0 / 361.0;
    for (band, colour) in bands.iter().zip([30.0, 60.0]) {
        assert_eq!((band.width(), band.height()), (300, 200));
        assert_close(band.get(100, 150).unwrap(), colour * 200.0 / mean, 1e-3);
        assert_close(band.get(100, 151).unwrap(), colour * 100.0 / mean, 1e-3);
        assert_close(band.get(10, 10).unwrap(), colour, 1e-4);
    }
    let swapped =
        Files::new()
            .write("fine", &coarse, &[&|_, _| 30.0])
            .write("colours", &SITE, &[&fine]);
    assert!(swapped.refusal("fine", op).contains("swap the two rasters"));
}

#[tokio::test]
async fn both_sides_of_a_ridge_get_the_light_of_level_ground() {
    let (slope_degrees, sun_height) = (20f64, 40f64);
    let rise = slope_degrees.to_radians().tan() * SITE.cell;
    // a ridge from north to south, lit from the east
    let ridge = |column: usize, _: usize| 1000.0 - rise * (column as f64 - 150.0).abs();
    let light_on = |tilt_to_the_sun: f64| (sun_height + tilt_to_the_sun).to_radians().sin();
    let (east, west) = (light_on(slope_degrees), light_on(-slope_degrees));
    let c = 0.3;
    let image = |column: usize, _: usize| {
        let light = if column > 150 { east } else { west };
        1000.0 * (light + c)
    };
    let files = Files::new()
        .write("image", &SITE, &[&image])
        .write("dem", &SITE, &[&ridge]);
    let op = json!({
        "kind": "topographic_correction", "dem": "dem", "sun_height": sun_height, "sun_direction": 90,
    });
    let (even, _) = files.run("image", op).await;
    let level = 1000.0 * (sun_height.to_radians().sin() + c);
    // grid north is 1 degree from true north there
    for column in [50, 250] {
        assert_close(even.get(100, column).unwrap(), level, 0.02 * level);
    }
}
