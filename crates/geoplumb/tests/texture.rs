use geoplumb::caps::{CapsPattern, CapsSet, Constraint, RasterPattern, SetField, ValueKind};
use geoplumb::element::Transform;
use geoplumb::elements::{RasterSrc, Texture};
use geoplumb::{Bbox, Chunk, Crs, Engine, Graph, RasterChunk, WindowReq};
use terrano_core::{BandedRaster, Raster};

const WIDTH: usize = 96;
const HEIGHT: usize = 80;
const CELL: f64 = 1.0 / 1024.0;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

const MINIMUM: f64 = 10.0;
const MAXIMUM: f64 = 209.0;
const BINS: usize = 8;
const RADIUS: isize = 3;
const OFFSET: [isize; 2] = [2, -1];

fn grey_level(column: usize, row: usize) -> f64 {
    let nodata_hole = (20..35).contains(&column) && (30..45).contains(&row);
    let alone_in_the_hole = (column, row) == (27, 37);
    let flat_block = (50..70).contains(&column) && (40..60).contains(&row);
    let (x, y) = (column as f64, row as f64);
    match (nodata_hole, flat_block) {
        (true, _) if !alone_in_the_hole => f64::NAN,
        (_, true) => 100.0,
        _ => {
            (110.0 + 90.0 * (x * 0.7).sin() * (y * 0.5).cos() + 60.0 * (x * y * 0.9).sin()).round()
        }
    }
}

fn source() -> RasterSrc {
    let data = (0..WIDTH * HEIGHT)
        .map(|index| grey_level(index % WIDTH, index / WIDTH))
        .collect();
    let band = Raster::from_vec(WIDTH, HEIGHT, data, CELL, f64::NAN).unwrap();
    RasterSrc::new(
        BandedRaster::new(vec![band]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

fn texture() -> Texture {
    let offset = OFFSET.map(|offset| offset as i32);
    Texture::new(MINIMUM, MAXIMUM, BINS as u16, RADIUS as u32, offset).unwrap()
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

async fn whole_image(chunk_size: u32) -> RasterChunk {
    let mut graph = Graph::new();
    let image = graph.add_source(Box::new(source()));
    let texture = graph.add_transform(image, Box::new(texture()));
    graph.add_transform(texture, Box::new(ChunkSize(chunk_size)));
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
    let chunk = engine.pull(texture, request).await.unwrap();
    chunk.into_raster().unwrap()
}

fn bin(column: isize, row: isize) -> Option<usize> {
    let inside = (0..WIDTH as isize).contains(&column) && (0..HEIGHT as isize).contains(&row);
    let value = inside.then(|| grey_level(column as usize, row as usize))?;
    let bin_width = (MAXIMUM + 1.0 - MINIMUM) / BINS as f64;
    (!value.is_nan()).then(|| ((value.clamp(MINIMUM, MAXIMUM) - MINIMUM) / bin_width) as usize)
}

fn features_from_the_whole_matrix(column: usize, row: usize) -> Option<[f64; 8]> {
    let mut matrix = [[0.0; BINS]; BINS];
    let mut total = 0.0;
    for y in row as isize - RADIUS..=row as isize + RADIUS {
        for x in column as isize - RADIUS..=column as isize + RADIUS {
            if let (Some(first), Some(second)) = (bin(x, y), bin(x + OFFSET[0], y + OFFSET[1])) {
                matrix[first][second] += 1.0;
                matrix[second][first] += 1.0;
                total += 2.0;
            }
        }
    }
    if total == 0.0 || grey_level(column, row).is_nan() {
        return None;
    }
    let sum_over = |term: &dyn Fn(f64, f64, f64) -> f64| -> f64 {
        (0..BINS * BINS)
            .map(|cell| (cell / BINS, cell % BINS))
            .map(|(i, j)| (i, j, matrix[i][j] / total))
            .filter(|(.., frequency)| *frequency > 0.0)
            .map(|(i, j, frequency)| term(i as f64, j as f64, frequency))
            .sum()
    };
    let mean = sum_over(&|i, _, p| i * p);
    let variance = sum_over(&|i, _, p| (i - mean).powi(2) * p);
    let squared_variance = match variance.powi(2) < 1e-4 {
        true => 1.0,
        false => variance.powi(2),
    };
    let marginals = matrix.map(|row| row.iter().sum::<f64>() / total);
    let marginal_mean = marginals.iter().sum::<f64>() / BINS as f64;
    let marginal_variance = marginals
        .iter()
        .map(|marginal| (marginal - marginal_mean).powi(2))
        .sum::<f64>()
        / BINS as f64;
    Some([
        sum_over(&|_, _, p| p * p),
        sum_over(&|_, _, p| -p * p.log2()),
        sum_over(&|i, j, p| (i - mean) * (j - mean) * p) / squared_variance,
        sum_over(&|i, j, p| p / (1.0 + (i - j).powi(2))),
        sum_over(&|i, j, p| (i - j).powi(2) * p),
        sum_over(&|i, j, p| (i + j - 2.0 * mean).powi(3) * p),
        sum_over(&|i, j, p| (i + j - 2.0 * mean).powi(4) * p),
        (sum_over(&|i, j, p| i * j * p) - marginal_mean.powi(2)) / marginal_variance,
    ])
}

#[tokio::test]
async fn features_match_the_cooccurrence_matrix_of_every_window() {
    let image = whole_image(256).await;
    assert_eq!(image.bands.band_count(), 8);
    let bands: Vec<_> = image
        .bands
        .bands()
        .iter()
        .map(|b| b.to_raster().unwrap())
        .collect();
    let mut nodata_cells = 0;
    for row in 0..HEIGHT {
        for column in 0..WIDTH {
            let got: Vec<f64> = bands
                .iter()
                .map(|band| band.data()[row * WIDTH + column])
                .collect();
            let Some(expected) = features_from_the_whole_matrix(column, row) else {
                assert!(
                    got.iter().all(|value| value.is_nan()),
                    "{column},{row}: {got:?}"
                );
                nodata_cells += 1;
                continue;
            };
            for (feature, (got, expected)) in got.iter().zip(expected).enumerate() {
                assert!(
                    (got - expected).abs() <= 1e-6 * expected.abs().max(1.0),
                    "feature {feature} at {column},{row}: {got}, expected {expected}"
                );
            }
        }
    }
    assert_eq!(nodata_cells, 15 * 15, "the hole and the cell alone in it");
}

#[tokio::test]
async fn small_chunks_give_the_whole_image_bit_for_bit() {
    let bits = |image: &RasterChunk| -> Vec<Vec<u64>> {
        let bands = image.bands.bands().iter();
        bands
            .map(|band| {
                band.to_raster()
                    .unwrap()
                    .data()
                    .iter()
                    .map(|v| v.to_bits())
                    .collect()
            })
            .collect()
    };
    assert_eq!(bits(&whole_image(16).await), bits(&whole_image(256).await));
}
