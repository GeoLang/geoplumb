use geoplumb::elements::{DistanceUnits, Proximity, ProximityOptions};
use geoplumb::{Bbox, Chunk, Crs, RasterBands, RasterChunk, Transform, WindowReq};
use terrano_core::Raster;

const NODATA: f64 = f64::NAN;

fn gdal_defaults() -> ProximityOptions {
    ProximityOptions {
        target_values: Vec::new(),
        distance_units: DistanceUnits::Pixels,
        maximum_distance: None,
        nodata: 65535.0,
        use_input_nodata: false,
        fixed_buffer_value: None,
    }
}

fn distances(
    options: ProximityOptions,
    columns: usize,
    rows: usize,
    cell: f64,
    values: Vec<f64>,
) -> Vec<f64> {
    let bbox = Bbox::new(0.0, 0.0, columns as f64 * cell, rows as f64 * cell);
    let input = RasterChunk {
        bands: RasterBands::from_rasters(vec![
            Raster::from_vec(columns, rows, values, cell, f64::NAN).unwrap(),
        ])
        .unwrap(),
        bbox,
        resolution: cell,
        crs: Crs::from_epsg(32632).unwrap(),
    };
    let out = WindowReq {
        bbox,
        resolution: cell,
        time: None,
    };
    let output = Proximity::new(options, None)
        .compute(&out, &Chunk::Raster(input))
        .unwrap()
        .into_raster()
        .unwrap();
    output.bands.band(0).unwrap().to_raster().data().to_vec()
}

const ROW: [f64; 7] = [5.0, 0.0, 0.0, 0.0, 0.0, 0.0, 3.0];

#[test]
fn distances_in_pixels_from_every_nonzero_cell() {
    #[rustfmt::skip]
    let values = vec![
        0.0, 0.0, 0.0,
        0.0, 1.0, 0.0,
        0.0, 0.0, 0.0,
    ];
    let diagonal = f64::from(2f64.sqrt() as f32);
    #[rustfmt::skip]
    let expected = vec![
        diagonal, 1.0, diagonal,
        1.0, 0.0, 1.0,
        diagonal, 1.0, diagonal,
    ];
    assert_eq!(distances(gdal_defaults(), 3, 3, 1.0, values), expected);
}

#[test]
fn cells_past_the_maximum_distance_from_a_target_value_get_nodata() {
    let options = ProximityOptions {
        target_values: vec![3.0],
        maximum_distance: Some(2.0),
        ..gdal_defaults()
    };
    let got = distances(options, 7, 1, 1.0, ROW.to_vec());
    assert_eq!(got, [65535.0, 65535.0, 65535.0, 65535.0, 2.0, 1.0, 0.0]);
}

#[test]
fn georeferenced_units_scale_the_distance_and_the_maximum_distance() {
    let options = ProximityOptions {
        target_values: vec![3.0],
        distance_units: DistanceUnits::Georeferenced,
        maximum_distance: Some(60.0),
        ..gdal_defaults()
    };
    let got = distances(options, 7, 1, 30.0, ROW.to_vec());
    assert_eq!(got, [65535.0, 65535.0, 65535.0, 65535.0, 60.0, 30.0, 0.0]);
}

#[test]
fn a_fixed_buffer_value_replaces_distances_within_reach() {
    let options = ProximityOptions {
        target_values: vec![3.0],
        maximum_distance: Some(2.0),
        fixed_buffer_value: Some(1.0),
        ..gdal_defaults()
    };
    let got = distances(options, 7, 1, 1.0, ROW.to_vec());
    assert_eq!(got, [65535.0, 65535.0, 65535.0, 65535.0, 1.0, 1.0, 0.0]);
}

#[test]
fn input_nodata_cells_get_nodata_only_with_use_input_nodata() {
    let values = vec![NODATA, 0.0, 3.0];
    let measured = distances(gdal_defaults(), 3, 1, 1.0, values.clone());
    assert_eq!(measured, [2.0, 1.0, 0.0]);
    let options = ProximityOptions {
        nodata: -1.0,
        use_input_nodata: true,
        ..gdal_defaults()
    };
    assert_eq!(distances(options, 3, 1, 1.0, values), [-1.0, 1.0, 0.0]);
}
