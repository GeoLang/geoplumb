use geoplumb::caps::{BandDtypes, BandKinds, Dtype, RasterCaps, ResRange, ValueKind};
use geoplumb::elements::{Connectedness, Sieve};
use geoplumb::{
    Bbox, Caps, Chunk, Crs, Error, InputArea, RasterBands, RasterChunk, Transform, WindowReq,
};
use terrano_core::Raster;

const CELL: f64 = 1.0;
const NODATA: f64 = f64::NAN;

fn sieved(sieve: &Sieve, columns: usize, rows: usize, values: Vec<f64>) -> Vec<f64> {
    let bbox = Bbox::new(0.0, 0.0, columns as f64 * CELL, rows as f64 * CELL);
    let input = RasterChunk {
        bands: RasterBands::from_rasters(vec![
            Raster::from_vec(columns, rows, values, CELL, f64::NAN).unwrap(),
        ])
        .unwrap(),
        bbox,
        resolution: CELL,
        crs: Crs::from_epsg(32632).unwrap(),
    };
    let out = WindowReq {
        bbox,
        resolution: CELL,
        time: None,
    };
    let output = sieve
        .compute(&out, &Chunk::Raster(input))
        .unwrap()
        .into_raster()
        .unwrap();
    output
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec()
}

fn same_cells(left: &[f64], right: &[f64]) -> bool {
    left.len() == right.len()
        && left
            .iter()
            .zip(right)
            .all(|(a, b)| a == b || (a.is_nan() && b.is_nan()))
}

#[test]
fn a_small_polygon_takes_its_largest_neighbours_value() {
    #[rustfmt::skip]
    let values = vec![
        5.0, 5.0, 7.0, 7.0,
        5.0, 9.0, 7.0, 7.0,
        5.0, 5.0, 7.0, 7.0,
    ];
    let got = sieved(
        &Sieve::new(2, Connectedness::Four, None),
        4,
        3,
        values.clone(),
    );
    let mut expected = values;
    expected[5] = 7.0;
    assert_eq!(got, expected);
}

#[test]
fn eight_connectedness_joins_diagonal_cells_into_one_polygon() {
    #[rustfmt::skip]
    let values = vec![
        1.0, 1.0, 1.0, 1.0,
        1.0, 2.0, 1.0, 1.0,
        1.0, 1.0, 2.0, 1.0,
        1.0, 1.0, 1.0, 1.0,
    ];
    let four = sieved(
        &Sieve::new(2, Connectedness::Four, None),
        4,
        4,
        values.clone(),
    );
    assert_eq!(four, vec![1.0; 16]);
    let eight = sieved(
        &Sieve::new(2, Connectedness::Eight, None),
        4,
        4,
        values.clone(),
    );
    assert_eq!(eight, values);
}

#[test]
fn a_small_polygon_follows_small_neighbours_to_a_large_one() {
    // 2's only neighbour is the three cells of 3, whose largest neighbour is the four cells of 1
    #[rustfmt::skip]
    let values = vec![
        1.0, 1.0, 1.0,
        1.0, 3.0, 3.0,
        NODATA, 3.0, 2.0,
    ];
    let got = sieved(&Sieve::new(4, Connectedness::Four, None), 3, 3, values);
    #[rustfmt::skip]
    let expected = [
        1.0, 1.0, 1.0,
        1.0, 1.0, 1.0,
        NODATA, 1.0, 1.0,
    ];
    assert!(same_cells(&got, &expected), "{got:?}");
}

#[test]
fn a_small_polygon_beside_only_nodata_is_kept() {
    #[rustfmt::skip]
    let values = vec![
        1.0, 1.0, NODATA, NODATA,
        1.0, 1.0, NODATA, 4.0,
    ];
    let got = sieved(
        &Sieve::new(2, Connectedness::Eight, None),
        4,
        2,
        values.clone(),
    );
    assert!(same_cells(&got, &values), "{got:?}");
}

fn caps(dtype: Dtype) -> Caps {
    Caps::Raster(RasterCaps {
        dtypes: BandDtypes::from(dtype),
        bands: 1,
        crs: Crs::from_epsg(32632).unwrap(),
        resolution: ResRange::at_least(CELL),
        chunk_px: 256,
        value_kinds: BandKinds::from(ValueKind::Categorical),
        masked: false,
    })
}

fn configured(region: Option<Bbox>, dtype: Dtype) -> Result<Sieve, Error> {
    let mut sieve = Sieve::new(2, Connectedness::Four, region);
    let extent = Bbox::new(0.0, 0.0, 10.0, 10.0);
    sieve.configure(
        &caps(dtype),
        InputArea {
            grid: geoplumb::window::GridSpec {
                origin_x: 0.0,
                origin_y: 10.0,
                base_resolution: 1.0,
                chunk_px: 256,
                chunk_px_halving_levels: 0,
            },
            extent: Some(extent),
            data_bounds: Some(extent),
        },
        &caps(dtype),
    )?;
    Ok(sieve)
}

const CLASSES: Dtype = Dtype::U8 { nodata: Some(0) };

#[test]
fn a_float_band_is_refused() {
    assert!(matches!(
        configured(None, Dtype::F32),
        Err(Error::InvalidGraph(_))
    ));
    assert!(configured(None, CLASSES).is_ok());
}

#[test]
fn the_region_is_cut_to_the_input_extent() {
    let sieve = configured(Some(Bbox::new(-5.0, -5.0, 5.0, 5.0)), CLASSES).unwrap();
    assert_eq!(sieve.region(), Some(Bbox::new(0.0, 0.0, 5.0, 5.0)));
    let outside = configured(Some(Bbox::new(20.0, 20.0, 30.0, 30.0)), CLASSES);
    assert!(matches!(outside, Err(Error::InvalidGraph(_))));
}

#[test]
fn the_identity_includes_the_region() {
    let left = configured(Some(Bbox::new(0.0, 0.0, 5.0, 5.0)), CLASSES).unwrap();
    let right = configured(Some(Bbox::new(5.0, 5.0, 10.0, 10.0)), CLASSES).unwrap();
    assert_ne!(left.identity(), right.identity());
}
