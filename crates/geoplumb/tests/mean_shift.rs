use geoplumb::caps::{CapsPattern, CapsSet, Constraint, RasterPattern, SetField, ValueKind};
use geoplumb::element::Transform;
use geoplumb::elements::{MeanShift, RasterSrc};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, WindowReq};
use terrano_core::{BandedRaster, Raster};

const WIDTH: usize = 72;
const HEIGHT: usize = 56;
const CELL: f64 = 1.0 / 1024.0;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

const FIELD_EDGE: usize = 30;
const FIELD_VALUES: [f64; 2] = [100.0, 160.0];
const NOISE: f64 = 6.0;

fn field(column: usize) -> usize {
    usize::from(column >= FIELD_EDGE)
}

fn is_nodata(column: usize, row: usize) -> bool {
    (40..46).contains(&column) && (20..27).contains(&row)
}

fn noisy_fields(column: usize, row: usize) -> f64 {
    if is_nodata(column, row) {
        return f64::NAN;
    }
    let (x, y) = (column as f64, row as f64);
    FIELD_VALUES[field(column)] + NOISE * (x * 12.9898 + y * 78.233).sin()
}

fn source(band_values: &[&dyn Fn(usize, usize) -> f64]) -> RasterSrc {
    let bands = band_values
        .iter()
        .map(|value| {
            let data = (0..WIDTH * HEIGHT)
                .map(|index| value(index % WIDTH, index / WIDTH))
                .collect();
            Raster::from_vec(WIDTH, HEIGHT, data, CELL, f64::NAN).unwrap()
        })
        .collect();
    RasterSrc::new(
        BandedRaster::new(bands).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

struct ChunkSize(u32);

impl Transform for ChunkSize {
    fn identity(&self) -> String {
        format!("ChunkSize {}", self.0)
    }

    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::one(CapsPattern::Raster(RasterPattern {
            chunk_px: SetField::one(self.0),
            ..RasterPattern::default()
        })))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        Ok(Chunk::Raster(input.raster()?.crop_to(&out.bbox)))
    }
}

async fn smoothed(
    source: RasterSrc,
    chunk_size: u32,
    (radius, range): (u32, f64),
) -> Vec<Vec<f64>> {
    let mut graph = Graph::new();
    let image = graph.add_source(Box::new(source));
    let mean_shift = MeanShift::new(radius, range).unwrap();
    let smoothed = graph.add_transform(image, Box::new(mean_shift));
    graph.add_transform(smoothed, Box::new(ChunkSize(chunk_size)));
    let engine = Engine::new(graph, 64 << 20).unwrap();
    let request = WindowReq {
        bbox: Bbox {
            min_x: ORIGIN_X,
            max_x: ORIGIN_X + WIDTH as f64 * CELL,
            max_y: ORIGIN_Y,
            min_y: ORIGIN_Y - HEIGHT as f64 * CELL,
        },
        resolution: CELL,
        time: None,
    };
    let chunk = engine.pull(smoothed, request).await.unwrap();
    let bands = chunk.into_raster().unwrap().bands;
    bands
        .bands()
        .iter()
        .map(|band| band.to_raster().unwrap().data().to_vec())
        .collect()
}

#[tokio::test]
async fn mean_shift_flattens_each_field_and_keeps_the_edge_between_them() {
    let bands = smoothed(source(&[&noisy_fields]), 64, (5, 25.0)).await;
    for (index, &value) in bands[0].iter().enumerate() {
        let (column, row) = (index % WIDTH, index / WIDTH);
        if is_nodata(column, row) {
            assert!(value.is_nan(), "column {column} row {row} is {value}");
            continue;
        }
        let expected = FIELD_VALUES[field(column)];
        assert!(
            (value - expected).abs() < NOISE / 3.0,
            "column {column} row {row} is {value}, its field {expected}"
        );
    }
}

#[tokio::test]
async fn two_chunk_sizes_give_the_same_values() {
    let image = || source(&[&noisy_fields]);
    let whole = smoothed(image(), 128, (3, 12.0)).await;
    let chunked = smoothed(image(), 16, (3, 12.0)).await;
    for (index, (whole, chunked)) in whole[0].iter().zip(&chunked[0]).enumerate() {
        assert_eq!(whole.to_bits(), chunked.to_bits(), "cell {index}");
    }
}

#[tokio::test]
async fn an_edge_in_the_second_band_is_kept_in_both() {
    let flat_noise = |column: usize, row: usize| {
        let (x, y) = (column as f64, row as f64);
        50.0 + NOISE * (x * 39.346 + y * 11.135).sin()
    };
    let split = |column: usize, _: usize| FIELD_VALUES[field(column)];
    let bands = smoothed(source(&[&flat_noise, &split]), 64, (4, 25.0)).await;
    for (index, &value) in bands[1].iter().enumerate() {
        let expected = FIELD_VALUES[field(index % WIDTH)];
        assert!(
            (value - expected).abs() < 1e-3,
            "cell {index} is {value}, its field {expected}"
        );
    }
}
