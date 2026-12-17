use geoplumb::caps::ValueKind;
use geoplumb::elements::{Pansharpen, RasterSrc};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, RasterChunk, WindowReq};
use terrano_core::{BandedRaster, Raster};

// more than one 256 px chunk each way
const COLUMNS: usize = 320;
const ROWS: usize = 280;
const BANDS: usize = 2;
const RATIO: usize = 4;
const RADIUS: isize = 9;
const NORTH: f64 = 5_000_000.0;
const WEST: f64 = 600_000.0;

fn panchromatic_value(column: usize, row: usize) -> f64 {
    400.0 + ((column * 37 + row * 91) % 113) as f64 + (column as f64 * 0.05).sin() * 60.0
}

fn multispectral_value(band: usize, column: usize, row: usize) -> f64 {
    200.0 * (band + 1) as f64 + ((column * 13 + row * 29) % 47) as f64
}

fn source(
    (columns, rows): (usize, usize),
    cell: f64,
    bands: usize,
    value: impl Fn(usize, usize, usize) -> f64,
) -> RasterSrc {
    let bands = (0..bands)
        .map(|band| {
            let values = (0..columns * rows)
                .map(|index| value(band, index % columns, index / columns))
                .collect();
            Raster::from_vec(columns, rows, values, cell, f64::NAN).unwrap()
        })
        .collect();
    RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        WEST,
        NORTH,
        Crs::from_epsg(32631).unwrap(),
        ValueKind::Continuous,
    )
}

fn engine_of(
    panchromatic: RasterSrc,
    multispectral: RasterSrc,
) -> geoplumb::Result<(Engine, NodeId)> {
    let mut graph = Graph::new();
    let panchromatic = graph.add_source(Box::new(panchromatic));
    let multispectral = graph.add_source(Box::new(multispectral));
    let bands = graph.raster_bands(multispectral)?;
    let node = graph.add_fanin(
        &[panchromatic, multispectral],
        Box::new(Pansharpen::new(bands)),
    );
    Ok((Engine::new(graph, 64 << 20)?, node))
}

fn whole_panchromatic() -> RasterSrc {
    source((COLUMNS, ROWS), 1.0, 1, |_, column, row| {
        panchromatic_value(column, row)
    })
}

fn multispectral(columns: usize) -> RasterSrc {
    source(
        (columns, ROWS / RATIO),
        RATIO as f64,
        BANDS,
        multispectral_value,
    )
}

async fn whole_image(engine: &Engine, node: NodeId, resolution: f64) -> RasterChunk {
    let request = WindowReq {
        bbox: Bbox::new(WEST, NORTH - ROWS as f64, WEST + COLUMNS as f64, NORTH),
        resolution,
        time: None,
    };
    let chunk = engine.pull(node, request).await.unwrap();
    chunk.raster().unwrap().clone()
}

fn keys_weights(position: f64) -> (isize, [f64; 5]) {
    let nearest = (position + 0.5).floor();
    let offset = position - nearest;
    let weights = std::array::from_fn(|tap| {
        let distance = (tap as f64 - 2.0 - offset).abs();
        if distance <= 1.0 {
            1.5 * distance.powi(3) - 2.5 * distance.powi(2) + 1.0
        } else if distance <= 2.0 {
            -0.5 * distance.powi(3) + 2.5 * distance.powi(2) - 4.0 * distance + 2.0
        } else {
            0.0
        }
    });
    (nearest as isize, weights)
}

fn clamped(index: isize, length: usize) -> usize {
    index.clamp(0, length as isize - 1) as usize
}

fn reference(band: usize, column: usize, row: usize) -> f64 {
    let mut sum = 0.0;
    for down in -RADIUS..=RADIUS {
        for right in -RADIUS..=RADIUS {
            sum += panchromatic_value(
                clamped(column as isize + right, COLUMNS),
                clamped(row as isize + down, ROWS),
            );
        }
    }
    let smooth = sum / ((2 * RADIUS + 1) as f64).powi(2);
    let position = |index: usize| (index as f64 + 0.5) / RATIO as f64 - 0.5;
    let (nearest_column, column_weights) = keys_weights(position(column));
    let (nearest_row, row_weights) = keys_weights(position(row));
    let mut upsampled = 0.0;
    for (down, row_weight) in (-2..).zip(row_weights) {
        for (right, column_weight) in (-2..).zip(column_weights) {
            let value = multispectral_value(
                band,
                clamped(nearest_column + right, COLUMNS / RATIO),
                clamped(nearest_row + down, ROWS / RATIO),
            );
            upsampled += value * row_weight * column_weight;
        }
    }
    upsampled * panchromatic_value(column, row) / smooth
}

#[tokio::test]
async fn every_pixel_equals_the_unchunked_formula_to_the_image_edge() {
    let (engine, node) = engine_of(whole_panchromatic(), multispectral(COLUMNS / RATIO)).unwrap();
    assert!(engine.grid(node).chunk_px < COLUMNS as u32);
    let sharp = whole_image(&engine, node, 1.0).await;
    assert_eq!(sharp.bands.band_count(), BANDS);
    for (band, values) in sharp.bands.bands().iter().enumerate() {
        for (index, &value) in values.to_raster().unwrap().data().iter().enumerate() {
            let (column, row) = (index % COLUMNS, index / COLUMNS);
            let expected = reference(band, column, row);
            assert!(
                (value - expected).abs() < 1e-6 * expected,
                "band {band} column {column} row {row}: {value}, expected {expected}"
            );
        }
    }
}

#[tokio::test]
async fn cells_without_either_input_are_nodata_and_stay_out_of_the_mean() {
    let hole = (100, 100);
    let panchromatic = source((COLUMNS, ROWS), 1.0, 1, |_, column, row| {
        if (column, row) == hole {
            f64::NAN
        } else {
            500.0
        }
    });
    let covered_columns = COLUMNS / 2;
    let (engine, node) = engine_of(panchromatic, multispectral(covered_columns / RATIO)).unwrap();
    let extent = engine.extent(node).unwrap();
    assert_eq!(extent.width(), COLUMNS as f64);
    let sharp = whole_image(&engine, node, 1.0).await;
    let band = sharp.bands.band(0).unwrap().to_raster().unwrap();
    for (index, value) in band.data().iter().enumerate() {
        let cell = (index % COLUMNS, index / COLUMNS);
        let absent = cell == hole || cell.0 >= covered_columns;
        assert_eq!(value.is_nan(), absent, "{cell:?}: {value}");
    }
    // the mean of the other cells is still 500, so the ratio beside the hole is one as in an image without it
    let flat = source((COLUMNS, ROWS), 1.0, 1, |_, _, _| 500.0);
    let (flat_engine, flat_node) = engine_of(flat, multispectral(covered_columns / RATIO)).unwrap();
    let without_hole = whole_image(&flat_engine, flat_node, 1.0).await;
    let without_hole = without_hole.bands.band(0).unwrap().to_raster().unwrap();
    let beside = 102 * COLUMNS + 101;
    assert_eq!(band.data()[beside], without_hole.data()[beside]);
}

#[tokio::test]
async fn a_pull_coarser_than_the_smoothing_window_is_the_multispectral_input() {
    let (engine, node) = engine_of(whole_panchromatic(), multispectral(COLUMNS / RATIO)).unwrap();
    let coarse = whole_image(&engine, node, 16.0).await;
    let value = coarse.bands.band(0).unwrap().to_raster().unwrap().data()[2 * coarse.width() + 3];
    let block: f64 = (0..16)
        .map(|index| multispectral_value(0, 12 + index % 4, 8 + index / 4))
        .sum();
    assert!((value - block / 16.0).abs() < 1e-3, "{value}");
}

#[test]
fn swapped_inputs_fail() {
    let Err(error) = engine_of(multispectral(COLUMNS / RATIO), whole_panchromatic()) else {
        panic!("a multispectral image passed as the panchromatic one");
    };
    assert!(error.to_string().contains("has one band, not 2"), "{error}");
}
