use std::collections::BTreeMap;
use std::io::Cursor;
use std::path::Path;
use std::time::Duration;

use geoplumb::elements::projected_envelope;
use geoplumb::export::ExportGrid;
use geoplumb::{Bbox, Crs};
use geoplumb_server::image_periods::{
    FoundPeriods, ImageCollections, ImagePeriodLimits, ImagePeriodRequest, ImageSearch, PeriodPlan,
    PeriodSummary, write_result,
};
use geoplumb_server::raster_op::RasterOpRefusal;
use serde_json::{Value, json};
use terrano_core::{
    CogParams, CogReader, Compression, GeoKeyDirectory, Nodata, Raster, SampleFormat, write_cog,
};

const API: &str = "https://archive.example/v1";
const LIMITS: ImagePeriodLimits = ImagePeriodLimits {
    memory_bytes: 1 << 30,
    download_bytes: 1 << 30,
    time: Duration::from_secs(60),
};
// 2 degrees east of the middle of zone 32, near the equator, where a degree is 111 km
const REGION: [f64; 4] = [9.0, 1.0, 9.01, 1.01];

struct Image {
    epsg: u32,
    left: f64,
    top: f64,
    cell_size: f64,
    side: usize,
}

impl Image {
    fn around_the_region(epsg: u32, cell_size: f64) -> Image {
        let [west, south, east, north] = REGION;
        let crs = Crs::from_epsg(epsg).unwrap();
        let area =
            projected_envelope(&Crs::wgs84(), &crs, &Bbox::new(west, south, east, north)).unwrap();
        Image {
            epsg,
            left: ((area.min_x - 2000.0) / 60.0).floor() * 60.0,
            top: ((area.max_y + 2000.0) / 60.0).ceil() * 60.0,
            cell_size,
            side: (6000.0 / cell_size) as usize,
        }
    }

    fn file(&self, kind: FileKind, value: impl Fn(f64, f64) -> f64) -> Vec<u8> {
        let values = (0..self.side * self.side)
            .map(|index| {
                let x = self.left + ((index % self.side) as f64 + 0.5) * self.cell_size;
                let y = self.top - ((index / self.side) as f64 + 0.5) * self.cell_size;
                value(x, y).round()
            })
            .collect();
        let raster =
            Raster::from_vec(self.side, self.side, values, self.cell_size, f64::NAN).unwrap();
        let (format, nodata) = match kind {
            FileKind::Band => (SampleFormat::U16, Some(Nodata::F64(0.0))),
            // sentinel-2's scene classification has no nodata value
            FileKind::Classes => (SampleFormat::U8, None),
        };
        let params = CogParams {
            tile_width: 128,
            tile_height: 128,
            overview_levels: 2,
            geo_keys: GeoKeyDirectory::projected(self.epsg as u16),
            origin_x: self.left,
            origin_y: self.top,
            pixel_width: self.cell_size,
            pixel_height: self.cell_size,
            compression: Compression::Deflate,
            format,
            nodata,
            ..CogParams::default()
        };
        let mut bytes = Cursor::new(Vec::new());
        write_cog(&raster, &params, &mut bytes).unwrap();
        bytes.into_inner()
    }
}

#[derive(Clone, Copy)]
enum FileKind {
    Band,
    Classes,
}

#[derive(Default)]
struct Archive {
    items: Vec<Value>,
    files: BTreeMap<String, Vec<u8>>,
}

impl Archive {
    fn add(&mut self, id: &str, day: &str, properties: Value, assets: Vec<(&str, f64, Vec<u8>)>) {
        let mut described = serde_json::Map::new();
        for (name, offset, bytes) in assets {
            let url = format!("https://archive.example/{id}/{name}.tif");
            described.insert(
                name.into(),
                json!({"href": url, "raster:bands": [{"scale": 0.0001, "offset": offset}]}),
            );
            self.files.insert(url, bytes);
        }
        let mut all = json!({"datetime": format!("{day}T10:30:00Z"), "eo:cloud_cover": 5, "platform": "sentinel-2a"});
        all.as_object_mut()
            .unwrap()
            .extend(properties.as_object().unwrap().clone());
        self.items.push(
            json!({"id": id, "bbox": [8.5, 0.5, 9.5, 1.5], "properties": all, "assets": described}),
        );
    }

    fn found(&self, request: Value) -> Result<FoundPeriods, String> {
        let request: ImagePeriodRequest = serde_json::from_value(request).unwrap();
        let search = ImageSearch::new(request, &collections())?;
        // an image can be in the answers of two searches
        let mut images = search.read_page(&json!({"features": self.items}))?.images;
        images.extend(images.clone());
        search.found(images)
    }

    fn planned(
        &self,
        request: Value,
        limits: ImagePeriodLimits,
    ) -> Result<PeriodPlan, RasterOpRefusal> {
        let found = self.found(request)?;
        let starts: Vec<Vec<u8>> = found
            .sample()
            .files()
            .map(|file| self.start_of(&file.url).to_vec())
            .collect();
        found.planned(&starts, limits)
    }

    fn start_of(&self, url: &str) -> &[u8] {
        let bytes = &self.files[url];
        &bytes[..bytes.len().min(4096)]
    }

    fn copy_blocks(&self, plan: &PeriodPlan, directory: &Path) {
        for file in plan.files() {
            let start = self.start_of(&file.url);
            let mut copy = start.to_vec();
            for (offset, length) in plan.blocks(&file, start).unwrap() {
                let (offset, end) = (offset as usize, (offset + length) as usize);
                copy.resize(copy.len().max(end), 0);
                copy[offset..end].copy_from_slice(&self.files[&file.url][offset..end]);
            }
            std::fs::write(directory.join(&file.name), copy).unwrap();
        }
    }

    fn result(&self, request: Value) -> Result<Computed, String> {
        let plan = self
            .planned(request, LIMITS)
            .map_err(|refusal| refusal.to_string())?;
        // the server stores the plan between the download and the run
        let plan: PeriodPlan =
            serde_json::from_str(&serde_json::to_string(&plan).unwrap()).unwrap();
        let directory = tempfile::tempdir().unwrap();
        self.copy_blocks(&plan, directory.path());
        let output = directory.path().join("result.tif");
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let summary = runtime.block_on(write_result(&plan, directory.path(), &output))?;
        let reader = CogReader::open(std::fs::File::open(&output).unwrap()).unwrap();
        let ExportGrid { cols, rows, .. } = plan.grid;
        assert_eq!(
            (reader.levels()[0].width, reader.levels()[0].height),
            (cols, rows)
        );
        let cells = reader.read_window_bands(0, 0, 0, cols, rows).unwrap();
        let bands: Vec<Vec<f64>> = cells
            .bands()
            .iter()
            .map(|band| band.data().to_vec())
            .collect();
        Ok(Computed {
            values: bands[0].clone(),
            bands,
            grid: plan.grid,
            summary,
        })
    }
}

struct Computed {
    // the first band
    values: Vec<f64>,
    bands: Vec<Vec<f64>>,
    grid: ExportGrid,
    summary: PeriodSummary,
}

impl Computed {
    fn assert_all(&self, expected: f64) {
        for value in &self.values {
            assert!((value - expected).abs() < 1e-6, "{value}, not {expected}");
        }
    }
}

fn collections() -> ImageCollections {
    let collections = json!([{
        "id": "test", "title": "Test", "credit": "Test images", "api": API, "collection": "scenes",
        "cell_size_metres": 10, "bands": {"red": "red", "nir": "nir", "swir2": "swir"},
        "clear_cells": {"asset": "scl", "values": [4, 5]}, "offset_already_applied": "applied"
    }, {
        "id": "radar", "title": "Radar", "credit": "Test images", "api": API, "collection": "radar",
        "cell_size_metres": 10, "bands": {"vv": "vv", "vh": "vh"}, "cells_are_values": true, "filters_by_cql2": true
    }]);
    ImageCollections::parse(&collections.to_string()).unwrap()
}

fn request(measure: &str, statistic: &str) -> Value {
    json!({
        "collection": "test", "measure": measure, "statistic": statistic,
        "period": ["2026-06-01", "2026-06-30"], "region": REGION
    })
}

fn same_everywhere(value: f64) -> impl Fn(f64, f64) -> f64 {
    move |_, _| value
}

// red and nir as stored numbers, and the class of every cell
fn scene(epsg: u32, red: f64, nir: f64, class: f64) -> Vec<(&'static str, f64, Vec<u8>)> {
    let bands = Image::around_the_region(epsg, 10.0);
    let classes = Image::around_the_region(epsg, 20.0);
    vec![
        (
            "red",
            -0.1,
            bands.file(FileKind::Band, same_everywhere(red)),
        ),
        (
            "nir",
            -0.1,
            bands.file(FileKind::Band, same_everywhere(nir)),
        ),
        (
            "scl",
            0.0,
            classes.file(FileKind::Classes, same_everywhere(class)),
        ),
    ]
}

#[test]
fn an_index_uses_the_offset_unless_the_archive_applied_it() {
    // 1500 and 4500 are 0.05 and 0.35 with the offset, and 0.15 and 0.45 without
    for (properties, expected) in [(json!({}), 0.75), (json!({"applied": true}), 0.5)] {
        let mut archive = Archive::default();
        archive.add(
            "a",
            "2026-06-10",
            properties,
            scene(32632, 1500.0, 4500.0, 4.0),
        );
        let result = archive.result(request("ndvi", "median")).unwrap();
        result.assert_all(expected);
        assert_eq!(result.grid.pixel_size, 10.0);
        assert_eq!(result.grid.origin_x % 10.0, 0.0);
        let summary = serde_json::to_value(&result.summary).unwrap();
        assert_eq!(summary["kind"], "values");
        assert_eq!(summary["images"][0]["days"], json!(["2026-06-10"]));
        assert_eq!(summary["images"][0]["square_metres_without_image"], 0.0);
    }
}

#[test]
fn a_cell_darker_than_the_offset_reflects_nothing() {
    // red of 900 is -0.01 with the offset, which puts the index above its range
    let mut archive = Archive::default();
    let dark_red = scene(32632, 900.0, 4500.0, 4.0);
    archive.add("a", "2026-06-10", json!({}), dark_red);
    for (measure, expected) in [("ndvi", 1.0), ("red", 0.0)] {
        archive
            .result(request(measure, "median"))
            .unwrap()
            .assert_all(expected);
    }
}

fn three_scenes() -> Archive {
    // ndvi of 0.2, 0.5 and 0.8 on three days, reflectances of 0.04/0.06, 0.02/0.06 and 0.02/0.18
    let mut archive = Archive::default();
    for (day, red, nir) in [
        ("2026-06-05", 1400.0, 1600.0),
        ("2026-06-15", 1200.0, 1600.0),
        ("2026-06-25", 1200.0, 2800.0),
    ] {
        archive.add(day, day, json!({}), scene(32632, red, nir, 4.0));
    }
    archive
}

#[test]
fn each_statistic_is_of_the_index_of_the_images() {
    let archive = three_scenes();
    for (statistic, expected) in [
        ("median", 0.5),
        ("mean", 0.5),
        ("lowest", 0.2),
        ("highest", 0.8),
        ("latest", 0.8),
        ("standard_deviation", 0.06f64.sqrt()),
        ("count", 3.0),
    ] {
        archive
            .result(request("ndvi", statistic))
            .unwrap()
            .assert_all(expected);
    }
    let mut lower_quarter = request("ndvi", "percentile");
    lower_quarter["percent"] = json!(25);
    archive.result(lower_quarter).unwrap().assert_all(0.35);
}

#[test]
fn a_cloudy_cell_is_left_out_and_a_cell_without_any_image_is_counted() {
    let bands = Image::around_the_region(32632, 10.0);
    let classes = Image::around_the_region(32632, 20.0);
    let middle = bands.left + 60.0 * 50.0;
    let mut archive = Archive::default();
    let half_cloudy = |cloud_is_west: bool| {
        classes.file(FileKind::Classes, move |x, _| {
            match (x < middle) == cloud_is_west {
                true => 9.0,
                false => 4.0,
            }
        })
    };
    let red = |value| {
        (
            "red",
            -0.1,
            bands.file(FileKind::Band, same_everywhere(value)),
        )
    };
    let first = vec![red(2000.0), ("scl", 0.0, half_cloudy(true))];
    archive.add("a", "2026-06-10", json!({}), first);
    let result = archive.result(request("red", "median")).unwrap();
    let west_columns = ((middle - result.grid.origin_x) / 10.0) as usize;
    assert!(west_columns > 10 && west_columns < result.grid.cols - 10);
    for (index, value) in result.values.iter().enumerate() {
        match index % result.grid.cols < west_columns {
            true => assert!(value.is_nan()),
            false => assert!((value - 0.1).abs() < 1e-6),
        }
    }
    let images = &result.summary.images[0];
    let west_area = (west_columns * result.grid.rows) as f64 * 100.0;
    assert_eq!(images.square_metres_without_image, west_area);
    assert_eq!((images.fewest_per_cell, images.most_per_cell), (0, 1));

    let second = vec![red(4000.0), ("scl", 0.0, half_cloudy(false))];
    archive.add("b", "2026-06-20", json!({}), second);
    let too_cloudy = vec![red(9000.0), ("scl", 0.0, half_cloudy(true))];
    archive.add("c", "2026-06-25", json!({"eo:cloud_cover": 61}), too_cloudy);
    let result = archive.result(request("red", "median")).unwrap();
    let first_row = &result.values[..result.grid.cols];
    assert!((first_row[0] - 0.3).abs() < 1e-6);
    assert!((first_row[result.grid.cols - 1] - 0.1).abs() < 1e-6);
    let images = &result.summary.images[0];
    assert_eq!((images.found, images.too_cloudy, images.used), (3, 1, 2));
    assert_eq!((images.fewest_per_cell, images.most_per_cell), (1, 1));
}

#[test]
fn an_image_of_the_next_utm_zone_lands_on_the_same_ground() {
    // red has a step at one meridian in both images, and the result has it at the same column
    let meridian = 9.005;
    let step = |epsg: u32| {
        let to_degrees =
            projicio_core::Transform::new(&format!("EPSG:{epsg}"), "EPSG:4326").unwrap();
        move |x: f64, y: f64| {
            let place = to_degrees
                .convert(projicio_core::Coord3d::new(x, y, 0.0))
                .unwrap();
            if place.x < meridian { 2000.0 } else { 5000.0 }
        }
    };
    let columns_of = |epsg: u32| -> Vec<usize> {
        let bands = Image::around_the_region(epsg, 10.0);
        let classes = Image::around_the_region(epsg, 20.0);
        let mut archive = Archive::default();
        archive.add(
            "a",
            "2026-06-10",
            json!({}),
            vec![
                ("red", -0.1, bands.file(FileKind::Band, step(epsg))),
                (
                    "scl",
                    0.0,
                    classes.file(FileKind::Classes, same_everywhere(4.0)),
                ),
            ],
        );
        let result = archive.result(request("red", "median")).unwrap();
        assert!(
            result
                .values
                .iter()
                .all(|value| (0.0999..0.4001).contains(value))
        );
        result
            .values
            .chunks(result.grid.cols)
            .map(|row| row.iter().filter(|value| **value < 0.25).count())
            .collect()
    };
    let (own_zone, next_zone) = (columns_of(32632), columns_of(32633));
    assert_eq!(own_zone.len(), next_zone.len());
    for (own, next) in own_zone.iter().zip(&next_zone) {
        assert!(own.abs_diff(*next) <= 1, "{own} and {next}");
    }
}

#[test]
fn tiles_and_reprocessed_copies_of_one_overpass_are_one_image() {
    let mut archive = Archive::default();
    let tile =
        |tile: &str, baseline: &str| json!({"grid:code": tile, "s2:processing_baseline": baseline});
    for (id, properties, red) in [
        ("copy", tile("MGRS-32NMF", "02.14"), 9000.0),
        ("newer copy", tile("MGRS-32NMF", "05.00"), 2000.0),
        ("next tile", tile("MGRS-32NNF", "05.00"), 2000.0),
    ] {
        archive.add(id, "2026-06-10", properties, scene(32632, red, 5000.0, 4.0));
    }
    let plan = archive.planned(request("red", "highest"), LIMITS).unwrap();
    // red and clouds of the newer copy and of the next tile
    assert_eq!(plan.files().len(), 4);
    let result = archive.result(request("red", "highest")).unwrap();
    result.assert_all(0.1);
    let images = &result.summary.images[0];
    assert_eq!((images.found, images.used, images.most_per_cell), (1, 1, 1));
}

#[test]
fn a_comparison_is_the_period_minus_the_earlier_one_with_its_areas() {
    let bands = Image::around_the_region(32632, 10.0);
    let clear = || {
        let classes = Image::around_the_region(32632, 20.0);
        (
            "scl",
            0.0,
            classes.file(FileKind::Classes, same_everywhere(4.0)),
        )
    };
    let mut archive = Archive::default();
    // nbr is 0.5 before, and after it is 0.23 in the west and 0.6 in the east
    let middle = bands.left + 3000.0;
    let nir = || {
        (
            "nir",
            0.0,
            bands.file(FileKind::Band, same_everywhere(4000.0)),
        )
    };
    let before = bands.file(FileKind::Band, same_everywhere(4000.0 / 3.0));
    let after = bands.file(FileKind::Band, move |x, _| match x < middle {
        true => 4000.0 * 0.77 / 1.23,
        false => 1000.0,
    });
    archive.add(
        "a",
        "2025-06-10",
        json!({}),
        vec![nir(), ("swir", 0.0, before), clear()],
    );
    archive.add(
        "b",
        "2026-06-10",
        json!({}),
        vec![nir(), ("swir", 0.0, after), clear()],
    );
    let mut burn = request("nbr", "median");
    burn["compare_with"] = json!(["2025-06-01", "2025-06-30"]);
    let result = archive.result(burn.clone()).unwrap();
    let west_columns = ((middle - result.grid.origin_x) / 10.0) as usize;
    let first_row = &result.values[..result.grid.cols];
    // stored numbers are whole, which moves the index by less than 0.0002
    assert!((first_row[0] + 0.27).abs() < 2e-4, "{}", first_row[0]);
    assert!((first_row[result.grid.cols - 1] - 0.1).abs() < 2e-4);
    let change = result.summary.change.unwrap();
    assert_eq!(
        (change.least_change, change.rose_square_metres),
        (0.27, 0.0)
    );
    burn["least_change"] = json!(0.05);
    let change = archive
        .result(burn.clone())
        .unwrap()
        .summary
        .change
        .unwrap();
    let area = |columns: usize| (columns * result.grid.rows) as f64 * 100.0;
    assert_eq!(change.fell_square_metres, area(west_columns));
    assert_eq!(
        change.rose_square_metres,
        area(result.grid.cols - west_columns)
    );

    burn["compare_with"] = json!(["2026-06-02", "2026-06-30"]);
    let reason = archive.found(burn).err().unwrap();
    assert!(
        reason.contains("compare_with has to start before"),
        "{reason}"
    );
}

#[test]
fn a_refusal_names_a_cell_size_that_then_fits() {
    let archive = three_scenes();
    let needed = archive.planned(request("ndvi", "median"), LIMITS).unwrap();
    let tight = [
        (
            "MiB of images would have to be downloaded",
            ImagePeriodLimits {
                download_bytes: needed.download_bytes - 1,
                ..LIMITS
            },
        ),
        (
            "cells are too many",
            ImagePeriodLimits {
                memory_bytes: needed.memory_bytes - 1,
                ..LIMITS
            },
        ),
        (
            "Computing it takes about",
            ImagePeriodLimits {
                time: Duration::from_millis(5),
                ..LIMITS
            },
        ),
    ];
    for (problem, limits) in tight {
        let mut asked = request("ndvi", "median");
        let RasterOpRefusal::TooLarge {
            reason,
            finest_cell_size_metres: Some(finest),
        } = archive.planned(asked.clone(), limits).unwrap_err()
        else {
            panic!("no cell size is named");
        };
        assert!(reason.contains(problem), "{reason}");
        assert!(finest > 10.0);
        asked["cell_size"] = json!(finest);
        let plan = archive.planned(asked, limits).unwrap();
        assert_eq!(plan.grid.pixel_size, finest);
    }
    let mut country = request("ndvi", "median");
    country["region"] = json!([6.0, 0.0, 12.0, 6.0]);
    let refusal = archive.planned(country, LIMITS).unwrap_err().to_string();
    assert!(refusal.contains("cells are too many"), "{refusal}");
}

#[test]
fn a_coarser_cell_size_gives_the_same_index() {
    let mut coarse = request("ndvi", "median");
    for cell_size in [15.0, 40.0] {
        coarse["cell_size"] = json!(cell_size);
        let result = three_scenes().result(coarse.clone()).unwrap();
        assert_eq!(result.grid.pixel_size, cell_size);
        result.assert_all(0.5);
    }
}

#[test]
fn a_request_out_of_range_and_a_period_without_images_are_refused() {
    let archive = three_scenes();
    let with = |field: &str, value: Value| {
        let mut asked = request("ndvi", "median");
        asked[field] = value;
        archive.found(asked).err().unwrap_or_default()
    };
    for (field, value, reason) in [
        ("collection", json!("other"), "there is no collection other"),
        ("measure", json!("depth"), "there is no measure depth"),
        ("measure", json!("evi"), "no band for evi"),
        (
            "period",
            json!(["2026-06-31", "2026-07-01"]),
            "is not a day",
        ),
        (
            "period",
            json!(["2026-06-30", "2026-06-01"]),
            "ends before it starts",
        ),
        (
            "period",
            json!(["2024-06-01", "2024-06-30"]),
            "there is no image",
        ),
        (
            "period",
            json!(["2026-06-01&x=1", "2026-06-30"]),
            "is not a day",
        ),
        ("region", json!([9.0, 1.0, 8.0, 2.0]), "is not west, south"),
        ("region", json!([9.0, 85.0, 9.1, 85.1]), "UTM"),
        (
            "cell_size",
            json!(5),
            "the finest one of these images is 10",
        ),
        ("percent", json!(20), "goes with the statistic percentile"),
        ("most_cloud_percent", json!(101), "goes from 0 to 100"),
        ("most_cloud_percent", json!(1), "all 3 images"),
        ("least_change", json!(0.1), "needs compare_with"),
    ] {
        let refused = with(field, value.clone());
        assert!(refused.contains(reason), "{field} {value}: {refused}");
    }
}

#[test]
fn a_period_takes_60_images_and_no_more() {
    let mut archive = Archive::default();
    for number in 0..61 {
        let taken = format!("2026-06-{:02}T{:02}:00:00Z", 1 + number / 24, number % 24);
        archive.add(
            &format!("{number}"),
            "2026-06-01",
            json!({ "datetime": taken }),
            vec![("red", 0.0, Vec::new()), ("scl", 0.0, Vec::new())],
        );
    }
    let refused = archive.found(request("red", "median")).err().unwrap();
    assert!(refused.contains("there are 61 images"), "{refused}");
    archive.items.pop();
    assert!(archive.found(request("red", "median")).is_ok());
}

#[test]
fn an_answer_cannot_send_the_server_to_other_addresses() {
    let asked: ImagePeriodRequest = serde_json::from_value(request("red", "median")).unwrap();
    let search = ImageSearch::new(asked, &collections()).unwrap();
    let elsewhere = json!({"features": [], "links": [{"rel": "next", "href": "https://other.example/v1/search"}]});
    assert!(search.read_page(&elsewhere).is_err());
    let more =
        json!({"features": [], "links": [{"rel": "next", "href": format!("{API}/search?page=2")}]});
    assert!(search.read_page(&more).unwrap().next.is_some());
    for href in [
        "file:///etc/passwd",
        "s3://bucket/red.tif",
        "http://10.0.0.1/red.tif",
    ] {
        let item = json!({"id": "a", "bbox": [8, 0, 10, 2],
            "properties": {"datetime": "2026-06-10T10:00:00Z", "eo:cloud_cover": 1},
            "assets": {"red": {"href": href, "raster:bands": [{"scale": 1, "offset": 0}]}, "scl": {"href": href}}});
        let page = search.read_page(&json!({"features": [item]})).unwrap();
        assert!(page.images.is_empty(), "{href}");
    }
}

#[test]
fn a_band_without_a_scale_is_refused() {
    let asked: ImagePeriodRequest = serde_json::from_value(request("red", "median")).unwrap();
    let search = ImageSearch::new(asked, &collections()).unwrap();
    let file = json!({"href": "https://archive.example/a.tif"});
    let item = json!({"id": "a", "bbox": [8, 0, 10, 2],
        "properties": {"datetime": "2026-06-10T10:00:00Z", "eo:cloud_cover": 1},
        "assets": {"red": file, "scl": file}});
    let reason = search
        .read_page(&json!({"features": [item]}))
        .err()
        .unwrap();
    assert!(reason.contains("no scale and offset"), "{reason}");
}

// reflectance in the west and east half, stored with the offset of -0.1
fn red_in_halves(west: f64, east: f64) -> Vec<(&'static str, f64, Vec<u8>)> {
    classed_red_in_halves([west, east], [4.0, 4.0])
}

fn middle() -> f64 {
    Image::around_the_region(32632, 10.0).left + 3000.0
}

fn classed_red_in_halves(red: [f64; 2], class: [f64; 2]) -> Vec<(&'static str, f64, Vec<u8>)> {
    let middle = middle();
    let halves =
        move |[west, east]: [f64; 2]| move |x: f64, _| if x < middle { west } else { east };
    let bands = Image::around_the_region(32632, 10.0);
    let classes = Image::around_the_region(32632, 20.0);
    let stored = red.map(|reflectance| (reflectance + 0.1) * 10_000.0);
    vec![
        ("red", -0.1, bands.file(FileKind::Band, halves(stored))),
        ("scl", 0.0, classes.file(FileKind::Classes, halves(class))),
    ]
}

impl Computed {
    // the first and the last cell of a row, of every band
    fn halves(&self) -> [Vec<f64>; 2] {
        [0, self.grid.cols - 1].map(|cell| self.bands.iter().map(|band| band[cell]).collect())
    }

    fn west_area(&self) -> f64 {
        let columns = ((middle() - self.grid.origin_x) / 10.0) as usize;
        (columns * self.grid.rows) as f64 * 100.0
    }

    fn east_area(&self) -> f64 {
        (self.grid.cols * self.grid.rows) as f64 * 100.0 - self.west_area()
    }
}

fn assert_values(got: &[f64], expected: &[f64]) {
    assert_eq!(got.len(), expected.len());
    for (got, expected) in got.iter().zip(expected) {
        let is_same = match expected.is_nan() {
            true => got.is_nan(),
            false => (got - expected).abs() < 1e-5,
        };
        assert!(is_same, "{got}, not {expected}");
    }
}

fn yearly_request(result: &str, first_year: i32) -> Value {
    let mut asked = request("red", "median");
    asked["result"] = json!(result);
    asked["first_year"] = json!(first_year);
    asked
}

fn yearly_archive(values: &[(i32, f64, f64)]) -> Archive {
    let mut archive = Archive::default();
    for (year, west, east) in values {
        let day = format!("{year}-06-10");
        archive.add(&day, &day, json!({}), red_in_halves(*west, *east));
        // outside of the days of every year
        let day = format!("{year}-08-10");
        archive.add(&day, &day, json!({}), red_in_halves(0.9, 0.9));
    }
    archive
}

#[test]
fn a_trend_is_of_the_same_days_of_each_year_and_significant_only_where_it_is_steady() {
    // the west rises by 0.02 a year, the east goes up and down, and 2023 has no image
    let archive = yearly_archive(&[
        (2020, 0.10, 0.30),
        (2021, 0.12, 0.10),
        (2022, 0.14, 0.32),
        (2024, 0.18, 0.12),
        (2025, 0.20, 0.31),
        (2026, 0.22, 0.11),
    ]);
    let result = archive.result(yearly_request("trend", 2020)).unwrap();
    let [west, east] = result.halves();
    // 2 of the 720 orders of six values rise or fall throughout
    assert_values(&west, &[0.02, 0.02, 2.0 / 720.0]);
    assert!(east[0].is_nan() && !east[1].is_nan() && east[2] > 0.05);
    let summary = serde_json::to_value(&result.summary).unwrap();
    assert_eq!(
        summary["trend"],
        json!({
            "first_year": 2020, "last_year": 2026, "fell_square_metres": 0.0,
            "rose_square_metres": result.west_area(),
            "not_significant_square_metres": result.east_area(),
            "too_few_years_square_metres": 0.0
        })
    );
    assert_eq!(summary["first_band_drawn_as"], "fall_and_rise");
    assert_eq!(summary["band_names"].as_array().unwrap().len(), 3);
    let used: Vec<u64> = summary["images"]
        .as_array()
        .unwrap()
        .iter()
        .map(|year| year["used"].as_u64().unwrap())
        .collect();
    assert_eq!(used, [1, 1, 1, 0, 1, 1, 1]);
}

#[test]
fn a_cell_with_a_clear_image_in_four_years_has_no_trend() {
    let mut archive = yearly_archive(&[
        (2022, 0.10, 0.10),
        (2023, 0.12, 0.12),
        (2024, 0.14, 0.14),
        (2025, 0.16, 0.16),
    ]);
    let cloud_in_the_east = classed_red_in_halves([0.18, 0.9], [4.0, 9.0]);
    archive.add("cloudy", "2026-06-10", json!({}), cloud_in_the_east);
    let result = archive.result(yearly_request("trend", 2022)).unwrap();
    let [west, east] = result.halves();
    assert_values(&west, &[0.02, 0.02, 2.0 / 120.0]);
    assert_values(&east, &[f64::NAN; 3]);
    let summary = serde_json::to_value(&result.summary).unwrap();
    assert_eq!(
        summary["trend"]["too_few_years_square_metres"],
        result.east_area()
    );

    archive.items.pop();
    let refused = archive.found(yearly_request("trend", 2022)).err().unwrap();
    assert!(refused.contains("4 of 5 years have an image"), "{refused}");
}

#[test]
fn an_unusual_year_is_measured_against_the_spread_of_the_years_before() {
    let archive = yearly_archive(&[
        (2021, 0.10, 0.10),
        (2022, 0.12, 0.12),
        (2023, 0.14, 0.14),
        (2024, 0.16, 0.16),
        (2025, 0.18, 0.18),
        (2026, 0.24, 0.10),
    ]);
    let result = archive.result(yearly_request("unusual", 2021)).unwrap();
    // the mean is 0.14, and a sum of squares of 0.004 over 4 is 0.001
    let deviation = 0.001f64.sqrt();
    let [west, east] = result.halves();
    assert_values(&west, &[0.1 / deviation, 0.1]);
    assert_values(&east, &[-0.04 / deviation, -0.04]);
    let summary = serde_json::to_value(&result.summary).unwrap();
    assert_eq!(
        summary["unusual"],
        json!({
            "first_year": 2021, "deviations": 2.0, "below_square_metres": 0.0,
            "above_square_metres": result.west_area()
        })
    );
}

#[test]
fn a_cloud_on_a_day_is_filled_from_the_days_before_and_after() {
    let mut archive = Archive::default();
    let cloud = classed_red_in_halves([0.9, 0.3], [9.0, 4.0]);
    archive.add("before", "2026-06-05", json!({}), red_in_halves(0.1, 0.1));
    archive.add("on the day", "2026-06-15", json!({}), cloud);
    archive.add("after", "2026-06-20", json!({}), red_in_halves(0.4, 0.4));
    let mut asked = request("red", "median");
    asked["result"] = json!("filled");
    asked["day"] = json!("2026-06-15");
    let result = archive.result(asked.clone()).unwrap();
    let [west, east] = result.halves();
    // 10 of the 15 days from 0.1 to 0.4 have passed
    assert_values(&west, &[0.3, 5.0]);
    assert_values(&east, &[0.3, 0.0]);
    let summary = serde_json::to_value(&result.summary).unwrap();
    assert_eq!(
        summary["filled"],
        json!({
            "day": "2026-06-15", "filled_square_metres": result.west_area(), "empty_square_metres": 0.0
        })
    );

    archive.items.pop();
    let result = archive.result(asked).unwrap();
    assert_values(&result.halves()[0], &[f64::NAN; 2]);
    assert!(result.halves()[1][0] > 0.29);
}

#[test]
fn a_season_has_days_of_the_year_that_go_on_after_new_year() {
    // ndvi of 0.2 and 0.8, as in three_scenes
    let (brown, green) = ((1400.0, 1600.0), (1200.0, 2800.0));
    let mut archive = Archive::default();
    for (day, (red, nir)) in [
        ("2025-10-02", brown),
        ("2025-11-01", brown),
        ("2025-12-01", green),
        ("2025-12-31", green),
        ("2026-01-30", brown),
        ("2026-03-01", brown),
    ] {
        archive.add(day, day, json!({}), scene(32632, red, nir, 4.0));
    }
    let mut asked = request("ndvi", "median");
    asked["result"] = json!("season");
    asked["period"] = json!(["2025-09-15", "2026-03-15"]);
    let result = archive.result(asked.clone()).unwrap();
    // 1 November is day 305 and 1 December 335, 31 December 365 and 30 January 395
    let [cell, _] = result.halves();
    assert_values(&[cell[0], cell[2]], &[320.0, 380.0]);
    assert!([335.0, 365.0].contains(&cell[1]), "{}", cell[1]);
    let summary = serde_json::to_value(&result.summary).unwrap();
    assert_eq!(summary["season"]["without_season_square_metres"], 0.0);

    for (measure, period, reason) in [
        ("red", ["2025-09-15", "2026-03-15"], "needs an index"),
        ("ndvi", ["2025-09-15", "2025-10-15"], "in 90 to 400 days"),
        ("ndvi", ["2025-09-15", "2027-03-15"], "in 90 to 400 days"),
    ] {
        asked["measure"] = json!(measure);
        asked["period"] = json!(period);
        let refused = archive.found(asked.clone()).err().unwrap();
        assert!(refused.contains(reason), "{refused}");
    }
}

#[test]
fn a_radar_image_is_in_decibels_and_needs_no_clouds_and_no_scale() {
    let mut archive = Archive::default();
    let bands = Image::around_the_region(32632, 10.0);
    // power is stored as it is, 100 and 1000 are 20 and 30 dB
    for (day, power) in [("2026-06-10", 100.0), ("2026-06-20", 1000.0)] {
        let file = bands.file(FileKind::Band, same_everywhere(power));
        archive.add(day, day, json!({}), vec![("vv", 0.0, file)]);
    }
    for item in &mut archive.items {
        item["properties"]
            .as_object_mut()
            .unwrap()
            .remove("eo:cloud_cover");
        item["assets"]["vv"]
            .as_object_mut()
            .unwrap()
            .remove("raster:bands");
    }
    let mut asked = request("vv", "mean");
    asked["collection"] = json!("radar");
    let result = archive.result(asked).unwrap();
    result.assert_all(25.0);
    assert_eq!(result.summary.images[0].most_per_cell, 2);
}

#[test]
fn an_archive_with_a_filter_gets_one_search_for_all_years() {
    let urls = |collection: &str, measure: &str| {
        let mut asked = yearly_request("trend", 2020);
        asked["collection"] = json!(collection);
        asked["measure"] = json!(measure);
        asked["period"] = json!(["2024-02-29", "2024-03-10"]);
        let asked: ImagePeriodRequest = serde_json::from_value(asked).unwrap();
        ImageSearch::new(asked, &collections()).unwrap().urls()
    };
    let with_filter = urls("radar", "vv");
    assert_eq!(with_filter.len(), 1);
    assert_eq!(with_filter[0].matches("T_INTERSECTS").count(), 5);
    // 2023 has no 29 February
    assert!(with_filter[0].contains("%272023-02-28T00:00:00Z%27,%272023-03-10T23:59:59Z%27"));
    assert!(!with_filter[0].contains('\'') && !with_filter[0].contains(' '));
    let without = urls("test", "red");
    assert_eq!(without.len(), 5);
    assert!(without[4].contains("datetime=2020-02-29T00:00:00Z/2020-03-10T23:59:59Z"));
}

#[test]
fn a_result_takes_its_own_settings_and_no_others() {
    let archive = three_scenes();
    let refused = |fields: Value| {
        let mut asked = request("ndvi", "median");
        asked
            .as_object_mut()
            .unwrap()
            .extend(fields.as_object().unwrap().clone());
        archive.found(asked).err().unwrap_or_default()
    };
    for (fields, reason) in [
        (json!({"result": "trend"}), "first_year goes with"),
        (json!({"first_year": 2020}), "first_year goes with"),
        (
            json!({"result": "trend", "first_year": 2023}),
            "are 4 years",
        ),
        (
            json!({"result": "unusual", "first_year": 2022}),
            "are 5 years",
        ),
        (json!({"result": "trend", "first_year": 1900}), "5 to 60"),
        (
            json!({"result": "trend", "first_year": -2147483648}),
            "5 to 60",
        ),
        (
            json!({"result": "trend", "first_year": 2020, "period": ["2025-01-01", "2026-06-30"]}),
            "at most a year",
        ),
        (
            json!({"result": "trend", "first_year": 2020, "compare_with": ["2025-06-01", "2025-06-30"]}),
            "compare_with goes with",
        ),
        (json!({"result": "filled"}), "day goes with"),
        (json!({"day": "2026-06-10"}), "day goes with"),
        (
            json!({"result": "filled", "day": "2026-07-01"}),
            "has to be in period",
        ),
        (json!({"result": "filled", "day": "soon"}), "is not a day"),
        (
            json!({"result": "filled", "day": "2026-06-10", "statistic": "mean"}),
            "take no statistic",
        ),
    ] {
        let got = refused(fields.clone());
        assert!(got.contains(reason), "{fields}: {got}");
    }
}

#[test]
fn a_run_takes_600_images_over_all_years_and_no_more() {
    let mut archive = Archive::default();
    for number in 0..601 {
        let year = 2016 + number / 60;
        let taken = format!(
            "{year}-06-{:02}T{:02}:00:00Z",
            1 + number % 30,
            8 + number / 30 % 2
        );
        let files = vec![("red", 0.0, Vec::new()), ("scl", 0.0, Vec::new())];
        let properties = json!({"datetime": taken});
        archive.add(&format!("{number}"), "2026-06-01", properties, files);
    }
    let refused = archive.found(yearly_request("trend", 2016)).err().unwrap();
    assert!(
        refused.contains("there are 601 images in 11 years"),
        "{refused}"
    );
    archive.items.pop();
    let refused = archive.found(yearly_request("trend", 2016)).err();
    assert_eq!(refused, None);
}
