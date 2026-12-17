use geoplumb::caps::ValueKind;
use geoplumb::elements::{
    Aspect, RasterSrc, RuggednessAlgorithm, TerrainIndex, TerrainIndexBand, gdaldem_aspect,
};
use geoplumb::{Bbox, Crs, Engine, Graph, Transform, WindowReq};
use terrano_core::{BandedRaster, Raster};

const W: usize = 600;
const H: usize = 400;
const CELL: f64 = 0.001;
const ORIGIN_X: f64 = 7.0;
const ORIGIN_Y: f64 = 47.0;

/// the window every test pulls, spanning the chunk border at pixel 256 in
/// both axes so a chunked pull has seams to get wrong
const PX0: usize = 20;
const PY0: usize = 20;
const COLS: usize = 320;
const ROWS: usize = 210;

/// halo the aspect plan asks for, so a reference patch can carry the same
const PAD: usize = 4;

fn dem_from(elevation: impl Fn(usize, usize) -> f64) -> Raster {
    let mut data = Vec::with_capacity(W * H);
    for row in 0..H {
        for col in 0..W {
            data.push(elevation(col, row));
        }
    }
    Raster::from_vec(W, H, data, CELL, f64::NAN).unwrap()
}

fn src_from(elevation: impl Fn(usize, usize) -> f64) -> RasterSrc {
    src_of(dem_from(elevation))
}

fn src_of(dem: Raster) -> RasterSrc {
    RasterSrc::new(
        BandedRaster::new(vec![dem]).unwrap(),
        ORIGIN_X,
        ORIGIN_Y,
        Crs::wgs84(),
        ValueKind::Continuous,
    )
}

/// an alpine-ish surface, aspect turning through every quadrant over it
fn rolling(col: usize, row: usize) -> f64 {
    let lon = ORIGIN_X + (col as f64 + 0.5) * CELL;
    let lat = ORIGIN_Y - (row as f64 + 0.5) * CELL;
    500.0 + 200.0 * (lon * 8.0).sin() * (lat * 8.0).cos()
}

fn test_window() -> Bbox {
    Bbox {
        min_x: ORIGIN_X + PX0 as f64 * CELL,
        max_x: ORIGIN_X + (PX0 + COLS) as f64 * CELL,
        max_y: ORIGIN_Y - PY0 as f64 * CELL,
        min_y: ORIGIN_Y - (PY0 + ROWS) as f64 * CELL,
    }
}

async fn pull(source: RasterSrc, transform: Box<dyn Transform>, bbox: Bbox) -> Raster {
    let mut g = Graph::new();
    let s = g.add_source(Box::new(source));
    let transformed = g.add_transform(s, transform);
    let engine = Engine::new(g, 64 << 20).unwrap();
    let chunk = engine
        .pull(
            transformed,
            WindowReq {
                bbox,
                resolution: CELL,
                time: None,
            },
        )
        .await
        .unwrap()
        .into_raster()
        .unwrap();
    chunk
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .into_owned()
}

async fn pull_aspect(source: RasterSrc) -> Vec<f64> {
    let band = pull(source, Box::new(Aspect::default()), test_window()).await;
    assert_eq!((band.width(), band.height()), (COLS, ROWS));
    band.data().to_vec()
}

async fn assert_uniform_aspect(elevation: fn(usize, usize) -> f64, want: f64) {
    for (i, got) in pull_aspect(src_from(elevation)).await.iter().enumerate() {
        assert_eq!(*got, want, "cell {i}");
    }
}

#[tokio::test]
async fn a_plane_faces_one_way_over_its_whole_window() {
    // compass aspect faces downslope: rising eastward faces west (270),
    // rising northward faces south (180)
    assert_uniform_aspect(|col, _| col as f64 * 10.0, 270.0).await;
    assert_uniform_aspect(|_, row| (H - row) as f64 * 10.0, 180.0).await;
}

#[tokio::test]
async fn flat_ground_has_no_aspect_and_stays_nodata() {
    for (i, got) in pull_aspect(src_from(|_, _| 100.0)).await.iter().enumerate() {
        assert!(got.is_nan(), "flat cell {i} came back as {got}");
    }
}

#[tokio::test]
async fn aspect_is_seam_free_across_chunks() {
    let data = pull_aspect(src_from(rolling)).await;

    // reference: aspect over the padded window in one piece, pad cropped off
    let patch_cols = COLS + 2 * PAD;
    let patch_rows = ROWS + 2 * PAD;
    let mut patch = Vec::with_capacity(patch_cols * patch_rows);
    for row in 0..patch_rows {
        for col in 0..patch_cols {
            patch.push(rolling(PX0 - PAD + col, PY0 - PAD + row));
        }
    }
    let patch = Raster::from_vec(patch_cols, patch_rows, patch, CELL, f64::NAN).unwrap();
    let reference = gdaldem_aspect(&patch);

    for row in 0..ROWS {
        for col in 0..COLS {
            let got = data[row * COLS + col];
            let want = reference.data()[(row + PAD) * patch_cols + (col + PAD)];
            assert!(
                (got - want).abs() < 1e-9,
                "seam at ({col},{row}): chunked {got} vs reference {want}"
            );
        }
    }
}

// differences from the centre 10 are 4, -2, 2, -2, 2, -2, 0 and 0, so their squares sum to 36
const NEIGHBORHOOD: [f64; 9] = [14.0, 8.0, 12.0, 8.0, 10.0, 12.0, 8.0, 10.0, 10.0];

async fn pull_index(index: TerrainIndex, cells: [f64; 9]) -> Vec<f64> {
    let dem = Raster::from_vec(3, 3, cells.to_vec(), CELL, f64::NAN).unwrap();
    let whole_dem = Bbox {
        min_x: ORIGIN_X,
        max_x: ORIGIN_X + 3.0 * CELL,
        max_y: ORIGIN_Y,
        min_y: ORIGIN_Y - 3.0 * CELL,
    };
    let band = pull(
        src_of(dem),
        Box::new(TerrainIndexBand::new(index)),
        whole_dem,
    )
    .await;
    assert_eq!((band.width(), band.height()), (3, 3));
    band.data().to_vec()
}

async fn assert_centre_index(index: TerrainIndex, want: f64) {
    let values = pull_index(index, NEIGHBORHOOD).await;
    assert_eq!(values[4], want, "{index:?}");
    for (cell, value) in values.iter().enumerate().filter(|(cell, _)| *cell != 4) {
        assert!(
            value.is_nan(),
            "{index:?} border cell {cell} came back as {value}"
        );
    }
}

#[tokio::test]
async fn terrain_indices_match_the_gdaldem_formulas_on_one_neighborhood() {
    // riley is the root of the summed squared differences
    assert_centre_index(TerrainIndex::Ruggedness(RuggednessAlgorithm::Riley), 6.0).await;
    // wilson is the mean absolute difference, 14 / 8
    assert_centre_index(TerrainIndex::Ruggedness(RuggednessAlgorithm::Wilson), 1.75).await;
    // the centre minus the neighbour mean, 10 - 82 / 8
    assert_centre_index(TerrainIndex::TopographicPosition, -0.25).await;
    // the highest cell minus the lowest, 14 - 8
    assert_centre_index(TerrainIndex::Roughness, 6.0).await;
}

#[tokio::test]
async fn a_nodata_neighbour_makes_the_terrain_index_nodata() {
    let mut cells = NEIGHBORHOOD;
    cells[8] = f64::NAN;
    let values = pull_index(TerrainIndex::Roughness, cells).await;
    assert!(values[4].is_nan(), "centre came back as {}", values[4]);
}
