#![cfg(feature = "onnx")]

use std::path::{Path, PathBuf};
use std::sync::Arc;

use futures::future::BoxFuture;
use geoplumb::caps::{Constraint, ValueKind};
use geoplumb::elements::CogSrc;
use geoplumb::window::{GridSpec, WindowReq};
use geoplumb::{Bbox, Chunk, Source};
use geoplumb_server::raster_op::{
    BuildingsPlan, BuildingsRun, RasterOpRefusal, RasterOpRequest, RasterOpSummary,
    find_buildings_op,
};
use projicio_core::{Coord3d, Transform};
use serde_json::{Value, json};
use terrano_core::{
    BandedRaster, CogParams, CogReader, Compression, GeoKeyDirectory, Raster, SampleFormat,
    write_cog_bands,
};

const WEST: f64 = 400_000.0;
const NORTH: f64 = 5_200_000.0;
const CELL: f64 = 0.2;
// the fixture model gives 32 cells a side, so a part has 448 and the photo has four
const COLUMNS: usize = 600;
const ROWS: usize = 500;

#[derive(Clone, Copy)]
struct Rectangle {
    column: usize,
    row: usize,
    columns: usize,
    rows: usize,
}

impl Rectangle {
    fn covers(&self, column: usize, row: usize) -> bool {
        (self.column..self.column + self.columns).contains(&column)
            && (self.row..self.row + self.rows).contains(&row)
    }

    fn square_metres(&self) -> f64 {
        (self.columns * self.rows) as f64 * CELL * CELL
    }
}

const IN_ONE_BLOCK: Rectangle = Rectangle {
    column: 40,
    row: 40,
    columns: 100,
    rows: 60,
};
const ACROSS_FOUR_PARTS: Rectangle = Rectangle {
    column: 400,
    row: 420,
    columns: 90,
    rows: 60,
};
const SHED: Rectangle = Rectangle {
    column: 300,
    row: 40,
    columns: 20,
    rows: 20,
};
const SKYLIGHT: Rectangle = Rectangle {
    column: 80,
    row: 60,
    columns: 10,
    rows: 10,
};

fn is_bright(column: usize, row: usize) -> bool {
    let bright = [IN_ONE_BLOCK, ACROSS_FOUR_PARTS, SHED];
    bright.iter().any(|it| it.covers(column, row)) && !SKYLIGHT.covers(column, row)
}

fn write_photo(path: &Path, bands: usize, cell: f64, format: SampleFormat) {
    let band = |_| {
        let cells = (0..COLUMNS * ROWS)
            .map(|index| match is_bright(index % COLUMNS, index / COLUMNS) {
                true => 220.0,
                false => 40.0,
            })
            .collect();
        Raster::from_vec(COLUMNS, ROWS, cells, cell, f64::NAN).unwrap()
    };
    let params = CogParams {
        tile_width: 256,
        tile_height: 256,
        overview_levels: 1,
        geo_keys: GeoKeyDirectory::projected(32632),
        origin_x: WEST,
        origin_y: NORTH,
        pixel_width: cell,
        pixel_height: cell,
        compression: Compression::Deflate,
        format,
        nodata: None,
        ..CogParams::default()
    };
    let bands = BandedRaster::new((0..bands).map(band).collect()).unwrap();
    write_cog_bands(&bands, &params, &mut std::fs::File::create(path).unwrap()).unwrap();
}

fn request(op: Value) -> RasterOpRequest {
    RasterOpRequest {
        op,
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    }
}

fn find_buildings() -> RasterOpRequest {
    request(json!({ "kind": "find_buildings" }))
}

fn model() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../geoplumb/tests/onnx_fixture/bright_buildings.onnx")
}

fn planned(photo: &Path, request: &RasterOpRequest) -> Result<BuildingsPlan, RasterOpRefusal> {
    let source = CogSrc::open_file(photo, ValueKind::Continuous, None).unwrap();
    let stored = CogReader::open(std::fs::File::open(photo).unwrap()).unwrap();
    let stored_format = stored.levels()[0].sample_format();
    BuildingsPlan::new(Arc::new(source), stored_format, request)
}

// none where onnxruntime is not installed
fn opened(photo: &Path, request: &RasterOpRequest) -> Option<BuildingsRun> {
    match planned(photo, request).unwrap().open(&model()) {
        Ok(run) => Some(run),
        Err(error)
            if error.contains("loading onnxruntime")
                && std::env::var("GEOPLUMB_REQUIRE_ONNX").as_deref() != Ok("1") =>
        {
            None
        }
        Err(error) => panic!("{error}"),
    }
}

fn features(output: &Path) -> Vec<Value> {
    let layer: Value = serde_json::from_str(&std::fs::read_to_string(output).unwrap()).unwrap();
    layer["features"].as_array().unwrap().clone()
}

fn areas(output: &Path) -> Vec<f64> {
    let area = |feature: &Value| feature["properties"]["square_metres"].as_f64().unwrap();
    let mut areas: Vec<f64> = features(output).iter().map(area).collect();
    areas.sort_by(f64::total_cmp);
    areas
}

fn assert_areas(output: &Path, expected: &[Rectangle]) {
    let found = areas(output);
    let mut expected: Vec<f64> = expected.iter().map(Rectangle::square_metres).collect();
    expected.sort_by(f64::total_cmp);
    let is_equal = found.len() == expected.len()
        && found
            .iter()
            .zip(&expected)
            .all(|(a, b)| (a - b).abs() < 0.01);
    assert!(is_equal, "{found:?} and {expected:?}");
}

#[tokio::test]
async fn buildings_are_whole_across_parts_and_small_patches_and_holes_are_left_out() {
    let directory = tempfile::tempdir().unwrap();
    let photo = directory.path().join("photo.tif");
    // the fourth band of a photo is infrared or opacity
    write_photo(&photo, 4, CELL, SampleFormat::U8);
    let Some(run) = opened(&photo, &find_buildings()) else {
        return;
    };
    assert_eq!(run.parts(), 4);
    let parts = tempfile::tempdir().unwrap();
    let output = directory.path().join("buildings.geojson");
    let summary = run.write(parts.path(), &output).await.unwrap();

    assert_areas(&output, &[IN_ONE_BLOCK, ACROSS_FOUR_PARTS]);
    let RasterOpSummary::Buildings {
        count,
        square_metres,
        notes,
    } = summary
    else {
        panic!("{summary:?}");
    };
    assert_eq!(count, 2);
    let expected = IN_ONE_BLOCK.square_metres() + ACROSS_FOUR_PARTS.square_metres();
    assert!((square_metres - expected).abs() < 0.01, "{square_metres}");
    assert!(notes.iter().any(|note| note.contains("IGN")), "{notes:?}");

    let to_utm = Transform::new("EPSG:4326", "EPSG:32632").unwrap();
    for feature in features(&output) {
        let rings = feature["geometry"]["coordinates"].as_array().unwrap();
        assert_eq!(rings.len(), 1);
        let ring = rings[0].as_array().unwrap();
        assert_eq!(ring.len(), 5, "{ring:?}");
        for corner in ring {
            let place = Coord3d::new(
                corner[0].as_f64().unwrap(),
                corner[1].as_f64().unwrap(),
                0.0,
            );
            let place = to_utm.convert(place).unwrap();
            let column = (place.x - WEST) / CELL;
            let row = (NORTH - place.y) / CELL;
            let is_a_corner = [IN_ONE_BLOCK, ACROSS_FOUR_PARTS].iter().any(|it| {
                let near = |a: f64, b: usize| (a - b as f64).abs() < 0.1;
                (near(column, it.column) || near(column, it.column + it.columns))
                    && (near(row, it.row) || near(row, it.row + it.rows))
            });
            assert!(is_a_corner, "{column} {row}");
        }
    }
}

#[tokio::test]
async fn a_smaller_smallest_building_keeps_the_shed() {
    let directory = tempfile::tempdir().unwrap();
    let photo = directory.path().join("photo.tif");
    write_photo(&photo, 3, CELL, SampleFormat::U8);
    let request = request(json!({ "kind": "find_buildings", "smallest_square_metres": 12.0 }));
    let Some(run) = opened(&photo, &request) else {
        return;
    };
    let parts = tempfile::tempdir().unwrap();
    let output = directory.path().join("buildings.geojson");
    run.write(parts.path(), &output).await.unwrap();
    assert_areas(&output, &[IN_ONE_BLOCK, ACROSS_FOUR_PARTS, SHED]);
}

#[tokio::test]
async fn a_run_goes_on_with_the_first_missing_part() {
    let directory = tempfile::tempdir().unwrap();
    let photo = directory.path().join("photo.tif");
    write_photo(&photo, 3, CELL, SampleFormat::U8);
    let Some(run) = opened(&photo, &find_buildings()) else {
        return;
    };
    let parts = tempfile::tempdir().unwrap();
    let first = directory.path().join("first.geojson");
    run.write(parts.path(), &first).await.unwrap();
    assert_eq!(BuildingsRun::finished_parts(parts.path()).unwrap(), 4);

    // a run that was stopped leaves the parts before the one it worked on, and maybe half a file
    std::fs::rename(
        parts.path().join("3.mask"),
        parts.path().join("3.unfinished"),
    )
    .unwrap();
    std::fs::write(parts.path().join("3.unfinished"), [255; 7]).unwrap();
    assert_eq!(BuildingsRun::finished_parts(parts.path()).unwrap(), 3);
    let second = directory.path().join("second.geojson");
    let run = opened(&photo, &find_buildings()).unwrap();
    run.write(parts.path(), &second).await.unwrap();
    assert_eq!(
        std::fs::read(&first).unwrap(),
        std::fs::read(&second).unwrap()
    );

    // an emptied part stays empty, so finished parts are read and not computed again
    let bytes = std::fs::read(parts.path().join("0.mask")).unwrap().len();
    std::fs::write(parts.path().join("0.mask"), vec![0; bytes]).unwrap();
    let third = directory.path().join("third.geojson");
    let run = opened(&photo, &find_buildings()).unwrap();
    run.write(parts.path(), &third).await.unwrap();
    assert!(areas(&third).iter().sum::<f64>() < areas(&first).iter().sum::<f64>());
}

#[tokio::test]
async fn parts_of_another_area_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let photo = directory.path().join("photo.tif");
    write_photo(&photo, 3, CELL, SampleFormat::U8);
    let Some(run) = opened(&photo, &find_buildings()) else {
        return;
    };
    let parts = tempfile::tempdir().unwrap();
    std::fs::write(parts.path().join("0.mask"), [0; 5]).unwrap();
    let output = directory.path().join("buildings.geojson");
    let error = run.write(parts.path(), &output).await.unwrap_err();
    assert!(error.contains("of another request"), "{error}");
}

#[test]
fn photos_the_model_was_not_made_for_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let refusal = |bands: usize, cell: f64, format: SampleFormat, request: &RasterOpRequest| {
        let photo = directory.path().join("photo.tif");
        write_photo(&photo, bands, cell, format);
        match planned(&photo, request) {
            Ok(_) => panic!("not refused"),
            Err(refusal) => refusal,
        }
    };
    let ordinary = find_buildings();
    let with_a_cell_size = RasterOpRequest {
        cell_size_metres: Some(0.5),
        ..find_buildings()
    };
    let tiny = request(json!({ "kind": "find_buildings", "smallest_square_metres": 1.0 }));
    let unknown = request(json!({ "kind": "find_buildings", "threshold": 1.0 }));
    for (bands, cell, format, request, reason) in [
        (1, CELL, SampleFormat::U8, &ordinary, "red, green and blue"),
        (3, CELL, SampleFormat::F32, &ordinary, "red, green and blue"),
        (3, 0.5, SampleFormat::U8, &ordinary, "0.3 m or less"),
        (3, CELL, SampleFormat::U8, &with_a_cell_size, "cell_size"),
        (3, CELL, SampleFormat::U8, &tiny, "the least is 10"),
        (3, CELL, SampleFormat::U8, &unknown, "threshold"),
    ] {
        let refusal = refusal(bands, cell, format, request).to_string();
        assert!(refusal.contains(reason), "{refusal}");
    }
}

struct WithExtent {
    photo: Arc<dyn Source>,
    extent: Bbox,
}

impl Source for WithExtent {
    fn constraint(&self) -> Constraint {
        self.photo.constraint()
    }

    fn identity(&self) -> String {
        format!("WithExtent {:?} {}", self.extent, self.photo.identity())
    }

    fn grid(&self) -> GridSpec {
        self.photo.grid()
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.extent)
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, geoplumb::Result<Chunk>> {
        self.photo.read(req)
    }
}

#[test]
fn more_than_25_square_kilometres_are_refused() {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("photo.tif");
    write_photo(&path, 3, CELL, SampleFormat::U8);
    let plan = |kilometres: f64| {
        let photo = WithExtent {
            photo: Arc::new(CogSrc::open_file(&path, ValueKind::Continuous, None).unwrap()),
            extent: Bbox::new(WEST, NORTH - 5000.0, WEST + kilometres * 1000.0, NORTH),
        };
        BuildingsPlan::new(Arc::new(photo), SampleFormat::U8, &find_buildings())
    };
    assert!(plan(4.9).is_ok());
    let Err(refusal) = plan(5.1) else {
        panic!("not refused");
    };
    assert!(matches!(refusal, RasterOpRefusal::TooLarge { .. }));
    assert!(refusal.to_string().contains("25 km²"), "{refusal}");
}

#[test]
fn a_region_cuts_the_area() {
    let directory = tempfile::tempdir().unwrap();
    let photo = directory.path().join("photo.tif");
    write_photo(&photo, 3, CELL, SampleFormat::U8);
    let to_degrees = Transform::new("EPSG:32632", "EPSG:4326").unwrap();
    let corner = |east: f64, south: f64| {
        let corner = Coord3d::new(WEST + east, NORTH - south, 0.0);
        to_degrees.convert(corner).unwrap()
    };
    let (north_west, south_east) = (corner(20.0, 20.0), corner(60.0, 50.0));
    let request = RasterOpRequest {
        region: Some([north_west.x, south_east.y, south_east.x, north_west.y]),
        ..find_buildings()
    };
    let grid = *planned(&photo, &request).unwrap().grid();
    // the box around a region in degrees is a little larger than the region in metres
    assert!((200..230).contains(&grid.cols), "{}", grid.cols);
    assert!((150..180).contains(&grid.rows), "{}", grid.rows);
    assert_eq!(grid.pixel_size, CELL);
}

#[test]
fn the_op_is_listed_like_the_others() {
    let entry = find_buildings_op();
    assert_eq!(entry["kind"], "find_buildings");
    assert_eq!(entry["x-input"], "raster");
    assert_eq!(entry["x-output"], "features");
    assert_eq!(entry["x-sets-cells"], true);
    let smallest = &entry["properties"]["smallest_square_metres"];
    assert_eq!(smallest["default"], 50.0);
    assert_eq!(smallest["minimum"], 10.0);
}
