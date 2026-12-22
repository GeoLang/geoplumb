use geoplumb::caps::{BandDtypes, BandKinds, Dtype, RasterCaps, ResRange, ValueKind};
use geoplumb::elements::{DistanceUnits, Proximity, ProximityOptions};
use geoplumb::{
    Bbox, Caps, Chunk, Crs, Error, InputArea, RasterBands, RasterChunk, Transform, WindowReq,
};
use terrano_core::{SampleGrid, TypedBand};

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
    values: Vec<u8>,
    nodata: Option<u8>,
) -> Vec<f64> {
    let bbox = Bbox::new(0.0, 0.0, columns as f64 * cell, rows as f64 * cell);
    let band = TypedBand::U8 {
        samples: SampleGrid::new(columns, rows, cell, values).unwrap(),
        nodata,
    };
    let input = RasterChunk {
        bands: RasterBands::new(vec![band]).unwrap(),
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
    output
        .bands
        .band(0)
        .unwrap()
        .to_raster()
        .unwrap()
        .data()
        .to_vec()
}

const ROW: [u8; 7] = [5, 0, 0, 0, 0, 0, 3];

#[test]
fn distances_in_pixels_from_every_nonzero_cell() {
    #[rustfmt::skip]
    let values = vec![
        0, 0, 0,
        0, 1, 0,
        0, 0, 0,
    ];
    let diagonal = f64::from(2f64.sqrt() as f32);
    #[rustfmt::skip]
    let expected = vec![
        diagonal, 1.0, diagonal,
        1.0, 0.0, 1.0,
        diagonal, 1.0, diagonal,
    ];
    assert_eq!(
        distances(gdal_defaults(), 3, 3, 1.0, values, None),
        expected
    );
}

#[test]
fn cells_past_the_maximum_distance_from_a_target_value_get_nodata() {
    let options = ProximityOptions {
        target_values: vec![3.0],
        maximum_distance: Some(2.0),
        ..gdal_defaults()
    };
    let got = distances(options, 7, 1, 1.0, ROW.to_vec(), None);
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
    let got = distances(options, 7, 1, 30.0, ROW.to_vec(), None);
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
    let got = distances(options, 7, 1, 1.0, ROW.to_vec(), None);
    assert_eq!(got, [65535.0, 65535.0, 65535.0, 65535.0, 1.0, 1.0, 0.0]);
}

#[test]
fn input_nodata_cells_get_nodata_only_with_use_input_nodata() {
    let values = vec![255, 0, 3];
    let from_three = ProximityOptions {
        target_values: vec![3.0],
        ..gdal_defaults()
    };
    let measured = distances(from_three.clone(), 3, 1, 1.0, values.clone(), Some(255));
    assert_eq!(measured, [2.0, 1.0, 0.0]);
    let options = ProximityOptions {
        nodata: -1.0,
        use_input_nodata: true,
        ..from_three
    };
    assert_eq!(
        distances(options, 3, 1, 1.0, values, Some(255)),
        [-1.0, 1.0, 0.0]
    );
}

#[test]
fn nodata_cells_are_targets_by_their_stored_value_as_in_gdal() {
    let nonzero_nodata = distances(gdal_defaults(), 3, 1, 1.0, vec![255, 0, 0], Some(255));
    assert_eq!(nonzero_nodata, [0.0, 1.0, 2.0]);
    let zero_nodata = distances(gdal_defaults(), 3, 1, 1.0, vec![0, 0, 5], Some(0));
    assert_eq!(zero_nodata, [2.0, 1.0, 0.0]);
    let options = ProximityOptions {
        target_values: vec![255.0],
        ..gdal_defaults()
    };
    let listed_nodata = distances(options, 3, 1, 1.0, vec![255, 0, 0], Some(255));
    assert_eq!(listed_nodata, [0.0, 1.0, 2.0]);
}

fn caps(dtype: Dtype) -> Caps {
    Caps::Raster(RasterCaps {
        dtypes: BandDtypes::from(dtype),
        bands: 1,
        crs: Crs::from_epsg(32632).unwrap(),
        resolution: ResRange::at_least(1.0),
        chunk_px: 256,
        value_kinds: BandKinds::from(ValueKind::Categorical),
        masked: false,
    })
}

fn configured(region: Option<Bbox>, dtype: Dtype) -> Result<Proximity, Error> {
    let mut proximity = Proximity::new(gdal_defaults(), region);
    let extent = Bbox::new(0.0, 0.0, 10.0, 10.0);
    proximity.configure(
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
        &caps(Dtype::F32),
    )?;
    Ok(proximity)
}

const CLASSES: Dtype = Dtype::U8 { nodata: Some(0) };

#[test]
fn a_float_band_is_refused() {
    assert!(matches!(
        configured(None, Dtype::F64),
        Err(Error::InvalidGraph(_))
    ));
    assert!(configured(None, CLASSES).is_ok());
}

#[test]
fn the_region_is_cut_to_the_input_extent() {
    let proximity = configured(Some(Bbox::new(-5.0, -5.0, 5.0, 5.0)), CLASSES).unwrap();
    assert_eq!(proximity.region(), Some(Bbox::new(0.0, 0.0, 5.0, 5.0)));
    let outside = configured(Some(Bbox::new(20.0, 20.0, 30.0, 30.0)), CLASSES);
    assert!(matches!(outside, Err(Error::InvalidGraph(_))));
}

#[test]
fn the_identity_includes_the_region() {
    let left = configured(Some(Bbox::new(0.0, 0.0, 5.0, 5.0)), CLASSES).unwrap();
    let right = configured(Some(Bbox::new(5.0, 5.0, 10.0, 10.0)), CLASSES).unwrap();
    assert_ne!(left.identity(), right.identity());
}
