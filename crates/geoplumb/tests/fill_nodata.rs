use geoplumb::caps::{BandDtypes, BandKinds, Dtype, RasterCaps, ResRange, ValueKind};
use geoplumb::elements::{FillNodata, RasterSrc};
use geoplumb::{
    Bbox, Caps, Chunk, Crs, Engine, Error, Graph, InputArea, RasterBands, RasterChunk, Transform,
    WindowReq,
};
use terrano_core::{BandedRaster, Raster};

const CELL: f64 = 1.0;
const NODATA: f64 = f64::NAN;

fn raster_chunk(columns: usize, rows: usize, values: Vec<f64>) -> RasterChunk {
    RasterChunk {
        bands: RasterBands::from_rasters(vec![
            Raster::from_vec(columns, rows, values, CELL, f64::NAN).unwrap(),
        ])
        .unwrap(),
        bbox: Bbox::new(0.0, 0.0, columns as f64 * CELL, rows as f64 * CELL),
        resolution: CELL,
        crs: Crs::from_epsg(32632).unwrap(),
    }
}

fn band_values(chunk: Chunk) -> Vec<f64> {
    let raster = chunk.into_raster().unwrap();
    raster
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec()
}

fn filled(element: &FillNodata, columns: usize, rows: usize, values: Vec<f64>) -> Vec<f64> {
    let input = raster_chunk(columns, rows, values);
    let out = WindowReq {
        bbox: input.bbox,
        resolution: CELL,
        time: None,
    };
    band_values(element.compute(&out, &Chunk::Raster(input)).unwrap())
}

fn same_cells(left: &[f64], right: &[f64]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a == b || (a.is_nan() && b.is_nan()))
}

#[test]
fn a_hole_averages_the_first_nearest_cell_of_each_quadrant_in_gdal_order() {
    let mut values: Vec<f64> = (0..5)
        .flat_map(|row| (0..5).map(move |column| (10 * row + column) as f64))
        .collect();
    values[12] = NODATA;
    let got = filled(&FillNodata::new(10.0, 0), 5, 5, values.clone());
    // the quadrants' cells: 12 above for top left, met before 21 at the same distance, 32 for bottom left, 23 for top right and 33 a diagonal away for bottom right
    let diagonal = 1.0 / 2f64.sqrt();
    let expected = (12.0 + 32.0 + 23.0 + 33.0 * diagonal) / (3.0 + diagonal);
    values[12] = f64::from(expected as f32);
    assert!(same_cells(&got, &values), "{got:?}");
}

#[test]
fn cells_past_the_maximum_distance_stay_nodata() {
    let values = vec![
        5.0, NODATA, NODATA, NODATA, NODATA, NODATA, NODATA, NODATA, 7.0,
    ];
    let got = filled(&FillNodata::new(2.0, 0), 9, 1, values);
    let expected = [5.0, 5.0, 5.0, NODATA, NODATA, NODATA, 7.0, 7.0, 7.0];
    assert!(same_cells(&got, &expected), "{got:?}");
}

#[test]
fn smoothing_averages_a_filled_cell_with_its_valid_neighbours_in_float32() {
    let values = vec![1.0, 2.0, 3.0, 4.0, NODATA, 6.0, 7.0, 8.0, 9.0];
    let got = filled(&FillNodata::new(10.0, 1), 3, 3, values);
    let diagonal = 1.0 / 2f64.sqrt();
    let interpolated = ((2.0 + 8.0 + 6.0 + 9.0 * diagonal) / (3.0 + diagonal)) as f32;
    let smoothed = (1.0f32 + 2.0 + 3.0 + 4.0 + interpolated + 6.0 + 7.0 + 8.0 + 9.0) / 9.0;
    assert_eq!(got[4], f64::from(smoothed));
}

#[test]
fn smoothing_leaves_the_first_row_alone() {
    let values = vec![1.0, NODATA, 3.0, 4.0, 5.0, 6.0, 7.0, 8.0, 9.0];
    let unsmoothed = filled(&FillNodata::new(10.0, 0), 3, 3, values.clone());
    let smoothed = filled(&FillNodata::new(10.0, 3), 3, 3, values);
    assert!(!unsmoothed[1].is_nan());
    assert_eq!(smoothed, unsmoothed);
}

#[tokio::test]
async fn chunked_pulls_equal_one_run_over_the_whole_raster() {
    let (columns, rows) = (300usize, 40usize);
    // a hole on the top edge across the 256 px chunk seam, and one wider than twice the maximum distance
    let hole = |row: usize, column: usize| {
        (row < 6 && (250..262).contains(&column))
            || ((10..30).contains(&row) && (100..130).contains(&column))
    };
    let values: Vec<f64> = (0..rows)
        .flat_map(|row| {
            (0..columns).map(move |column| {
                if hole(row, column) {
                    NODATA
                } else {
                    100.0 + (column as f64 * 0.13).sin() * 7.0 + row as f64 * 0.5
                }
            })
        })
        .collect();
    let element = || FillNodata::new(8.0, 2);
    let whole = filled(&element(), columns, rows, values.clone());
    assert!(whole.iter().any(|value| value.is_nan()));

    let source = RasterSrc::new(
        BandedRaster::new(vec![
            Raster::from_vec(columns, rows, values, CELL, f64::NAN).unwrap(),
        ])
        .unwrap(),
        0.0,
        rows as f64 * CELL,
        Crs::from_epsg(32632).unwrap(),
        ValueKind::Continuous,
    );
    let mut graph = Graph::new();
    let source = graph.add_source(Box::new(source));
    let fill = graph.add_transform(source, Box::new(element()));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let pulled = engine
        .pull(
            fill,
            WindowReq {
                bbox: Bbox::new(0.0, 0.0, columns as f64 * CELL, rows as f64 * CELL),
                resolution: CELL,
                time: None,
            },
        )
        .await
        .unwrap();
    assert!(same_cells(&band_values(pulled), &whole));
}

#[test]
fn an_integer_band_is_refused() {
    let caps = |dtype: Dtype| {
        Caps::Raster(RasterCaps {
            dtypes: BandDtypes::from(dtype),
            bands: 1,
            crs: Crs::from_epsg(32632).unwrap(),
            resolution: ResRange::at_least(CELL),
            chunk_px: 256,
            value_kinds: BandKinds::from(ValueKind::Continuous),
            masked: false,
        })
    };
    let configured = |dtype: Dtype| {
        FillNodata::new(8.0, 0).configure(
            &caps(dtype),
            InputArea {
                grid: geoplumb::window::GridSpec {
                    origin_x: 0.0,
                    origin_y: 0.0,
                    base_resolution: 1.0,
                    chunk_px: 256,
                    chunk_px_halving_levels: 0,
                },
                extent: None,
                data_bounds: None,
            },
            &caps(dtype),
        )
    };
    let heights = Dtype::I16 {
        nodata: Some(-9999),
    };
    assert!(matches!(configured(heights), Err(Error::InvalidGraph(_))));
    assert!(configured(Dtype::F32).is_ok());
}
