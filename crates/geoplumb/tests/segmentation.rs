use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::RasterSrc;
use geoplumb::labels::Label;
use geoplumb::segmentation::{
    SegmentClasses, SegmentationParameters, Segments, classified_segments, segment_class_source,
    segment_number_source, segments,
};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, Source, WindowReq};
use terrano_core::{BandedRaster, Raster};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, Point, Polygon, Ring};

const WIDTH: usize = 70;
const HEIGHT: usize = 50;
const CELL: f64 = 1.0 / 1024.0;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;
const CACHE_BYTES: usize = 64 << 20;

const PARAMETERS: SegmentationParameters = SegmentationParameters {
    radius: 3,
    range: 20.0,
    min_size: 1,
    tile_pixels: 512,
    most_segments: u32::MAX,
};

fn image(value: &dyn Fn(usize, usize) -> f64) -> Box<dyn Source> {
    let data = (0..WIDTH * HEIGHT)
        .map(|pixel| value(pixel % WIDTH, pixel / WIDTH))
        .collect();
    let band = Raster::from_vec(WIDTH, HEIGHT, data, CELL, f64::NAN).unwrap();
    Box::new(RasterSrc::new(
        BandedRaster::new(vec![band]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    ))
}

fn engine_of(source: Box<dyn Source>) -> (Engine, NodeId) {
    let mut graph = Graph::new();
    let node = graph.add_source(source);
    (Engine::new(graph, CACHE_BYTES).unwrap(), node)
}

async fn segmented(
    value: &dyn Fn(usize, usize) -> f64,
    parameters: SegmentationParameters,
) -> Arc<Segments> {
    let (engine, node) = engine_of(image(value));
    let part_file = tempfile::tempfile().unwrap();
    let segmented = segments(&engine, node, None, parameters, part_file)
        .await
        .unwrap();
    Arc::new(segmented)
}

async fn pixel_values(source: Box<dyn Source>) -> Vec<f64> {
    let (engine, node) = engine_of(source);
    let request = WindowReq {
        bbox: Bbox::new(
            ORIGIN_X,
            ORIGIN_Y - HEIGHT as f64 * CELL,
            ORIGIN_X + WIDTH as f64 * CELL,
            ORIGIN_Y,
        ),
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    let raster = chunk.raster().unwrap().crop_to(&request.bbox);
    raster.bands.bands()[0].to_raster().unwrap().data().to_vec()
}

fn rings(column: usize, row: usize) -> f64 {
    let (x, y) = (column as f64 - 33.0, row as f64 - 24.0);
    let ring = ((x * x + y * y).sqrt() / 6.0).floor();
    let noise = 14.0 * (column as f64 * 12.9898 + row as f64 * 78.233).sin();
    40.0 * (ring % 2.0) + noise
}

#[tokio::test]
async fn tile_sizes_do_not_change_the_segments() {
    for min_size in [1, 12] {
        let parameters = SegmentationParameters {
            min_size,
            ..PARAMETERS
        };
        let whole = segmented(&rings, parameters).await;
        assert!(whole.count() > 5, "{} segments", whole.count());
        let expected = pixel_values(segment_number_source(Arc::clone(&whole))).await;
        for tile_pixels in [7, 16, 33] {
            let tiled = segmented(
                &rings,
                SegmentationParameters {
                    tile_pixels,
                    ..parameters
                },
            )
            .await;
            assert_eq!(tiled.count(), whole.count(), "tiles of {tile_pixels}");
            let numbers = pixel_values(segment_number_source(Arc::clone(&tiled))).await;
            assert_eq!(numbers, expected, "tiles of {tile_pixels}");
        }
    }
}

#[tokio::test]
async fn segment_statistics_are_those_of_its_pixels() {
    let parameters = SegmentationParameters {
        min_size: 12,
        tile_pixels: 16,
        ..PARAMETERS
    };
    let segments = segmented(&rings, parameters).await;
    let numbers = pixel_values(segment_number_source(Arc::clone(&segments))).await;
    for segment in 1..=segments.count() {
        let values: Vec<f64> = (0..WIDTH * HEIGHT)
            .filter(|pixel| numbers[*pixel] == segment as f64)
            .map(|pixel| rings(pixel % WIDTH, pixel / WIDTH))
            .collect();
        assert!(values.len() >= 12, "segment {segment}: {}", values.len());
        assert_eq!(segments.pixels(segment), values.len() as u64);
        let mean = values.iter().sum::<f64>() / values.len() as f64;
        let squares: f64 = values.iter().map(|value| (value - mean).powi(2)).sum();
        let variance = squares / (values.len() - 1) as f64;
        assert!((segments.means(segment)[0] - mean).abs() < 1e-9);
        assert!((segments.variances(segment)[0] - variance).abs() < 1e-9);
    }
}

#[tokio::test]
async fn nodata_is_in_no_segment_and_separates_two() {
    let split = |column: usize, _: usize| if column == 30 { f64::NAN } else { 100.0 };
    let segments = segmented(
        &split,
        SegmentationParameters {
            tile_pixels: 16,
            min_size: 5000,
            ..PARAMETERS
        },
    )
    .await;
    assert_eq!(segments.count(), 2);
    let numbers = pixel_values(segment_number_source(segments)).await;
    for (pixel, number) in numbers.iter().enumerate() {
        match pixel % WIDTH {
            30 => assert!(number.is_nan(), "pixel {pixel} is {number}"),
            0..30 => assert_eq!(*number, 1.0, "pixel {pixel}"),
            _ => assert_eq!(*number, 2.0, "pixel {pixel}"),
        }
    }
}

#[tokio::test]
async fn small_segments_join_the_neighbour_with_the_closest_mean() {
    let in_block = |column: usize, row: usize, first_row: usize| {
        (29..31).contains(&column) && (first_row..first_row + 2).contains(&row)
    };
    let fields = |column: usize, row: usize| match (column, row) {
        _ if in_block(column, row, 10) => 125.0,
        _ if in_block(column, row, 31) => 175.0,
        (0..30, _) => 100.0,
        _ => 200.0,
    };
    let left_pixels = (30 * HEIGHT) as u64;
    let parameters = SegmentationParameters {
        tile_pixels: 16,
        ..PARAMETERS
    };
    assert_eq!(segmented(&fields, parameters).await.count(), 4);
    let below_the_block_size = SegmentationParameters {
        min_size: 4,
        ..parameters
    };
    assert_eq!(segmented(&fields, below_the_block_size).await.count(), 4);
    let merged = segmented(
        &fields,
        SegmentationParameters {
            min_size: 5,
            ..parameters
        },
    )
    .await;
    assert_eq!(merged.count(), 2);
    assert_eq!(merged.pixels(1), left_pixels);
    let left_sum = (left_pixels - 4) as f64 * 100.0 + 4.0 * 125.0;
    assert!((merged.means(1)[0] - left_sum / left_pixels as f64).abs() < 1e-9);
}

#[tokio::test]
async fn more_segments_than_the_most_are_an_error() {
    let checkers = |column: usize, row: usize| 100.0 * ((column + row) % 2) as f64;
    let (engine, node) = engine_of(image(&checkers));
    let parameters = SegmentationParameters {
        most_segments: 1000,
        ..PARAMETERS
    };
    let part_file = tempfile::tempfile().unwrap();
    let cut = segments(&engine, node, None, parameters, part_file).await;
    let Err(error) = cut else {
        panic!("{} pixels are {} segments", WIDTH * HEIGHT, WIDTH * HEIGHT);
    };
    assert!(
        matches!(error, geoplumb::Error::TooManySegments { most: 1000 }),
        "{error}"
    );
}

fn squares(column: usize, row: usize) -> f64 {
    let dark = (column / 10 + row / 10).is_multiple_of(2);
    let shade = (column / 10) as f64;
    let checkers = ((column + row) % 2) as f64;
    if dark {
        20.0 + shade
    } else {
        120.0 + shade + 4.0 * checkers
    }
}

fn at(column: f64, row: f64) -> Coord {
    Coord::new(ORIGIN_X + column * CELL, ORIGIN_Y - row * CELL)
}

fn point(column: f64, row: f64, class: i32) -> Label {
    let Coord { x, y } = at(column, row);
    Label {
        geometry: FeatureGeometry::Point(Point::new(x, y)),
        class,
    }
}

fn rectangle([left, top, right, bottom]: [f64; 4], class: i32) -> Label {
    let ring = [
        (left, top),
        (right, top),
        (right, bottom),
        (left, bottom),
        (left, top),
    ];
    let ring = ring.map(|(column, row)| at(column, row)).to_vec();
    Label {
        geometry: FeatureGeometry::Polygon(Polygon::new(Ring::new(ring), Vec::new())),
        class,
    }
}

async fn classified(
    segments: &Arc<Segments>,
    labels: Vec<Label>,
) -> geoplumb::Result<SegmentClasses> {
    let (engine, node) = engine_of(segment_number_source(Arc::clone(segments)));
    classified_segments(&engine, node, segments, labels, 50, 0).await
}

#[tokio::test]
async fn every_segment_gets_the_class_of_the_labelled_ones_like_it() {
    let segments = segmented(&squares, PARAMETERS).await;
    assert_eq!(segments.count(), 35);
    let labels = vec![
        point(5.5, 5.5, 3),
        point(25.5, 5.5, 3),
        point(45.5, 5.5, 3),
        rectangle([60.0, 0.0, 70.0, 10.0], 3),
        point(15.5, 5.5, 7),
        point(35.5, 5.5, 7),
        point(55.5, 5.5, 7),
        rectangle([0.0, 10.0, 10.0, 20.0], 7),
        rectangle([20.0, 10.0, 30.0, 14.0], 3),
    ];
    let trained = classified(&segments, labels).await.unwrap();
    assert_eq!(trained.labelled_segments, 8);
    let classes = pixel_values(segment_class_source(segments, &trained.classes)).await;
    for (pixel, class) in classes.iter().enumerate() {
        let expected = if squares(pixel % WIDTH, pixel / WIDTH) < 70.0 {
            3.0
        } else {
            7.0
        };
        assert_eq!(*class, expected, "pixel {pixel}");
    }
}

#[tokio::test]
async fn labels_of_two_classes_in_one_segment_are_an_error() {
    let segments = segmented(&squares, PARAMETERS).await;
    let labels = vec![point(5.5, 5.5, 3), rectangle([0.0, 0.0, 10.0, 8.0], 7)];
    let error = classified(&segments, labels).await.err().unwrap();
    assert!(error.to_string().contains("classes 3 and 7"), "{error}");
}
