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
        let images = search
            .periods()
            .iter()
            .map(|period| {
                let [first, last] = &period.0;
                let items: Vec<&Value> = self
                    .items
                    .iter()
                    .filter(|item| {
                        let day = &item["properties"]["datetime"].as_str().unwrap()[..10];
                        (first.as_str()..=last.as_str()).contains(&day)
                    })
                    .collect();
                search
                    .read_page(&json!({"features": items}))
                    .map(|page| page.images)
            })
            .collect::<Result<Vec<_>, _>>()?;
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
        let cells = reader.read_window(0, 0, 0, cols, rows).unwrap();
        Ok(Computed {
            values: cells.data().to_vec(),
            grid: plan.grid,
            summary,
        })
    }
}

struct Computed {
    values: Vec<f64>,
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
        assert!(
            search.read_page(&json!({"features": [item]})).is_err(),
            "{href}"
        );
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
