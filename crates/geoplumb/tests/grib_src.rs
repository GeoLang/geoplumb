use std::path::PathBuf;

use geoplumb::caps::ValueKind;
use geoplumb::element::Source;
use geoplumb::elements::RasterSrc;
use geoplumb::{Bbox, RasterChunk, WindowReq};

const MICRODEGREES: i32 = 1_000_000;

struct Grid {
    template: u16,
    first_lat: i32,
    first_lon: i32,
    scanning_mode: u8,
}

const COLUMNS: usize = 4;
const ROWS: usize = 3;
const POINTS: usize = COLUMNS * ROWS;

struct Packing {
    template: u16,
    packed_count: usize,
    reference: f32,
    binary_scale: i16,
    decimal_scale: i16,
    bits: u8,
}

fn section(number: u8, body: &[u8]) -> Vec<u8> {
    let mut out = ((body.len() + 5) as u32).to_be_bytes().to_vec();
    out.push(number);
    out.extend(body);
    out
}

fn sign_magnitude_32(value: i32) -> [u8; 4] {
    // grib2 signed integers are a sign bit above a magnitude
    let magnitude = value.unsigned_abs();
    match value < 0 {
        true => (magnitude | 0x8000_0000).to_be_bytes(),
        false => magnitude.to_be_bytes(),
    }
}

fn sign_magnitude_16(value: i16) -> [u8; 2] {
    let magnitude = value.unsigned_abs();
    match value < 0 {
        true => (magnitude | 0x8000).to_be_bytes(),
        false => magnitude.to_be_bytes(),
    }
}

fn grid_section(grid: &Grid) -> Vec<u8> {
    // body index is the wmo octet number minus six
    let mut body = vec![0u8; 67];
    body[1..5].copy_from_slice(&(POINTS as u32).to_be_bytes());
    body[7..9].copy_from_slice(&grid.template.to_be_bytes());
    body[9] = 6;
    body[25..29].copy_from_slice(&(COLUMNS as u32).to_be_bytes());
    body[29..33].copy_from_slice(&(ROWS as u32).to_be_bytes());
    body[37..41].copy_from_slice(&u32::MAX.to_be_bytes());
    body[41..45].copy_from_slice(&sign_magnitude_32(grid.first_lat));
    body[45..49].copy_from_slice(&sign_magnitude_32(grid.first_lon));
    body[49] = 0x30;
    body[58..62].copy_from_slice(&(MICRODEGREES as u32).to_be_bytes());
    body[62..66].copy_from_slice(&(MICRODEGREES as u32).to_be_bytes());
    body[66] = grid.scanning_mode;
    section(3, &body)
}

struct ProjectedGrid {
    template: u16,
    first_lat: i32,
    first_lon: u32,
    standard_lat: i32,
    orientation_lon: u32,
}

fn projected_grid_section(grid: &ProjectedGrid) -> Vec<u8> {
    // wmo templates 3.20 and 3.30 share octets up to the scanning mode, 3.30 adds four more fields
    let mut body = vec![0u8; 76];
    body[1..5].copy_from_slice(&(POINTS as u32).to_be_bytes());
    body[7..9].copy_from_slice(&grid.template.to_be_bytes());
    body[9] = 6;
    body[25..29].copy_from_slice(&(COLUMNS as u32).to_be_bytes());
    body[29..33].copy_from_slice(&(ROWS as u32).to_be_bytes());
    body[33..37].copy_from_slice(&sign_magnitude_32(grid.first_lat));
    body[37..41].copy_from_slice(&grid.first_lon.to_be_bytes());
    body[42..46].copy_from_slice(&sign_magnitude_32(grid.standard_lat));
    body[46..50].copy_from_slice(&grid.orientation_lon.to_be_bytes());
    body[50..54].copy_from_slice(&3_000_000u32.to_be_bytes());
    body[54..58].copy_from_slice(&3_000_000u32.to_be_bytes());
    body[59] = 0x40;
    body[60..64].copy_from_slice(&sign_magnitude_32(grid.standard_lat));
    body[64..68].copy_from_slice(&sign_magnitude_32(grid.standard_lat));
    if grid.template == 20 {
        body.truncate(60);
    }
    section(3, &body)
}

fn packing_section(packing: &Packing) -> Vec<u8> {
    let mut body = Vec::new();
    body.extend((packing.packed_count as u32).to_be_bytes());
    body.extend(packing.template.to_be_bytes());
    body.extend(packing.reference.to_be_bytes());
    body.extend(sign_magnitude_16(packing.binary_scale));
    body.extend(sign_magnitude_16(packing.decimal_scale));
    body.push(packing.bits);
    body.push(0);
    section(5, &body)
}

fn pack(values: &[u64], bits: usize) -> Vec<u8> {
    let mut out = vec![0u8; (values.len() * bits).div_ceil(8)];
    for (index, value) in values.iter().enumerate() {
        for bit in 0..bits {
            if (value >> (bits - 1 - bit)) & 1 == 1 {
                let position = index * bits + bit;
                out[position / 8] |= 0x80 >> (position % 8);
            }
        }
    }
    out
}

fn message(sections: &[Vec<u8>]) -> Vec<u8> {
    let mut out = b"GRIB\0\0\0\x02".to_vec();
    out.extend([0u8; 8]);
    out.extend(section(1, &[0u8; 16]));
    for s in sections {
        out.extend(s);
    }
    out.extend(b"7777");
    let length = out.len() as u64;
    out[8..16].copy_from_slice(&length.to_be_bytes());
    out
}

const MISSING_POINTS: [usize; 2] = [5, 10];

fn ieee_value(present_index: usize) -> f32 {
    present_index as f32 * 1.25 - 3.0
}

fn field_one_packed(point: usize) -> u64 {
    point as u64 * 3
}

fn field_two_packed(present_index: usize) -> u64 {
    100 + present_index as u64
}

fn fixture() -> Vec<u8> {
    // message one holds two fields sharing a bitmap, message two a
    // complex-packed field and a lambert conformal one
    let present: Vec<usize> = (0..POINTS)
        .filter(|p| !MISSING_POINTS.contains(p))
        .collect();
    let mut bitmap = vec![0u8];
    let mut flags = [0u8; 2];
    for point in &present {
        flags[point / 8] |= 0x80 >> (point % 8);
    }
    bitmap.extend(flags);
    let simple = |reference, binary_scale, decimal_scale, bits| Packing {
        template: 0,
        packed_count: present.len(),
        reference,
        binary_scale,
        decimal_scale,
        bits,
    };
    let four = section(4, &[0u8; 29]);
    let first = message(&[
        grid_section(&Grid {
            template: 0,
            first_lat: -MICRODEGREES,
            first_lon: 200 * MICRODEGREES,
            scanning_mode: 0x40,
        }),
        four.clone(),
        packing_section(&simple(10.0, -1, 1, 12)),
        section(6, &bitmap),
        section(
            7,
            &pack(
                &present
                    .iter()
                    .map(|p| field_one_packed(*p))
                    .collect::<Vec<_>>(),
                12,
            ),
        ),
        grid_section(&Grid {
            template: 0,
            first_lat: MICRODEGREES,
            first_lon: 10 * MICRODEGREES,
            scanning_mode: 0x80,
        }),
        four.clone(),
        packing_section(&simple(0.0, 0, 0, 8)),
        section(6, &[254]),
        section(
            7,
            &pack(
                &(0..present.len()).map(field_two_packed).collect::<Vec<_>>(),
                8,
            ),
        ),
    ]);
    let regular = Grid {
        template: 0,
        first_lat: MICRODEGREES,
        first_lon: 0,
        scanning_mode: 0,
    };
    let second = message(&[
        grid_section(&regular),
        four.clone(),
        packing_section(&Packing {
            template: 1,
            ..simple(0.0, 0, 0, 8)
        }),
        section(6, &[255]),
        section(7, &[0u8; 12]),
        grid_section(&Grid {
            template: 1,
            ..regular
        }),
        four.clone(),
        packing_section(&simple(0.0, 0, 0, 8)),
        section(6, &[255]),
        section(7, &[0u8; 12]),
    ]);
    // wmo template 5.4: the encoded value count, the template number and the precision, 1 for f32
    let mut ieee_packing = (present.len() as u32).to_be_bytes().to_vec();
    ieee_packing.extend(4u16.to_be_bytes());
    ieee_packing.push(1);
    let constant = simple(0.0, 0, 0, 0);
    let unmasked = Packing {
        packed_count: POINTS,
        ..constant
    };
    // the grid parameters of hrrr's conus and alaska grids, 2026-12-10 00z
    let third = message(&[
        grid_section(&regular),
        four.clone(),
        section(5, &ieee_packing),
        section(6, &bitmap),
        section(
            7,
            &(0..present.len())
                .flat_map(|index| ieee_value(index).to_be_bytes())
                .collect::<Vec<_>>(),
        ),
        projected_grid_section(&ProjectedGrid {
            template: 30,
            first_lat: 21_138_123,
            first_lon: 237_280_472,
            standard_lat: 38_500_000,
            orientation_lon: 262_500_000,
        }),
        four.clone(),
        packing_section(&unmasked),
        section(6, &[255]),
        section(7, &[]),
        projected_grid_section(&ProjectedGrid {
            template: 20,
            first_lat: 41_612_949,
            first_lon: 185_117_126,
            standard_lat: 60_000_000,
            orientation_lon: 225_000_000,
        }),
        four,
        packing_section(&unmasked),
        section(6, &[255]),
        section(7, &[]),
    ]);
    [first, second, third].concat()
}

fn fixture_path(dir: &tempfile::TempDir) -> PathBuf {
    let path = dir.path().join("fixture.grib2");
    std::fs::write(&path, fixture()).unwrap();
    path
}

async fn read_all(src: &RasterSrc) -> RasterChunk {
    let grid = src.grid();
    let bbox = Bbox::new(
        grid.origin_x,
        grid.origin_y - ROWS as f64,
        grid.origin_x + COLUMNS as f64,
        grid.origin_y,
    );
    let req = WindowReq {
        bbox,
        resolution: 1.0,
        time: None,
    };
    src.read(&req).await.unwrap().into_raster().unwrap()
}

fn assert_values(chunk: &RasterChunk, expected: &[f64]) {
    let actual = chunk.bands.bands()[0].to_raster().unwrap();
    let actual = actual.data();
    assert_eq!(actual.len(), expected.len());
    for (i, (a, e)) in actual.iter().zip(expected).enumerate() {
        assert!(
            (a.is_nan() && e.is_nan()) || (a - e).abs() < 1e-9,
            "pixel {i}: read {a}, expected {e}"
        );
    }
}

#[tokio::test]
async fn northward_rows_flip_and_bitmap_holes_are_nan() {
    let dir = tempfile::tempdir().unwrap();
    let src = RasterSrc::from_grib(fixture_path(&dir), 1, ValueKind::Continuous).unwrap();
    let grid = src.grid();
    // stored rows run north from -1, columns from 200 east, which is -160
    assert_eq!(
        (grid.origin_x, grid.origin_y, grid.base_resolution),
        (-160.5, 1.5, 1.0)
    );
    let expected: Vec<f64> = (0..ROWS)
        .flat_map(|row| (0..COLUMNS).map(move |column| (ROWS - 1 - row) * COLUMNS + column))
        .map(|point| match MISSING_POINTS.contains(&point) {
            true => f64::NAN,
            // grib-rs and gdal unpack in f32
            false => f64::from((10.0 + field_one_packed(point) as f32 * 0.5) * 0.1),
        })
        .collect();
    assert_values(&read_all(&src).await, &expected);
}

#[tokio::test]
async fn second_field_reuses_the_bitmap_and_runs_west() {
    let dir = tempfile::tempdir().unwrap();
    let src = RasterSrc::from_grib(fixture_path(&dir), 2, ValueKind::Continuous).unwrap();
    let grid = src.grid();
    assert_eq!((grid.origin_x, grid.origin_y), (6.5, 1.5));
    let mut stored = Vec::new();
    let mut present_index = 0;
    for point in 0..POINTS {
        if MISSING_POINTS.contains(&point) {
            stored.push(f64::NAN);
            continue;
        }
        stored.push(field_two_packed(present_index) as f64);
        present_index += 1;
    }
    let expected: Vec<f64> = (0..ROWS)
        .flat_map(|row| (0..COLUMNS).map(move |column| row * COLUMNS + COLUMNS - 1 - column))
        .map(|point| stored[point])
        .collect();
    assert_values(&read_all(&src).await, &expected);
}

#[test]
fn unsupported_fields_fail_naming_what_they_use() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_path(&dir);
    let failure = |message: usize| {
        RasterSrc::from_grib(&path, message, ValueKind::Continuous)
            .err()
            .expect("the field is refused")
            .to_string()
    };
    let matrix = failure(3);
    assert!(matrix.contains("template 5.1 is not read"), "{matrix}");
    let rotated = failure(4);
    assert!(rotated.contains("template 3.1 is not read"), "{rotated}");
    let past_end = failure(8);
    assert!(past_end.contains("holds 7 messages"), "{past_end}");
    let zero = failure(0);
    assert!(zero.contains("count from 1"), "{zero}");
}

#[tokio::test]
async fn ieee_values_spread_over_the_bitmap() {
    let dir = tempfile::tempdir().unwrap();
    let src = RasterSrc::from_grib(fixture_path(&dir), 5, ValueKind::Continuous).unwrap();
    let mut present_index = 0;
    let expected: Vec<f64> = (0..POINTS)
        .map(|point| {
            if MISSING_POINTS.contains(&point) {
                return f64::NAN;
            }
            present_index += 1;
            f64::from(ieee_value(present_index - 1))
        })
        .collect();
    assert_values(&read_all(&src).await, &expected);
}

#[test]
fn projected_grids_sit_where_gdal_places_them() {
    let dir = tempfile::tempdir().unwrap();
    let path = fixture_path(&dir);
    // gdal 3.13.3 origins of the full grids, moved up to a three row grid's top edge
    let cases = [
        (6, -2_699_020.142_521_929, -1_587_306.152_556_665),
        (7, -3_426_551.029_470_734, -4_098_804.103_145_909),
    ];
    for (message, origin_x, first_row_y) in cases {
        let src = RasterSrc::from_grib(&path, message, ValueKind::Continuous).unwrap();
        let grid = src.grid();
        let origin_y = first_row_y + 2.0 * 3000.0 + 1500.0;
        assert!(
            (grid.origin_x - origin_x).abs() < 1e-3 && (grid.origin_y - origin_y).abs() < 1e-3,
            "message {message}: origin {} {}, gdal {origin_x} {origin_y}",
            grid.origin_x,
            grid.origin_y
        );
        assert_eq!(grid.base_resolution, 3000.0);
    }
}

#[tokio::test]
async fn a_gaussian_grid_spaces_its_rows_evenly_from_the_first_to_the_last() {
    let mut grid = grid_section(&Grid {
        template: 40,
        first_lat: 3 * MICRODEGREES,
        first_lon: 358 * MICRODEGREES,
        scanning_mode: 0,
    });
    // a section starts with five bytes of length and number, and the last point follows the first point and flags
    grid[5 + 50..5 + 54].copy_from_slice(&sign_magnitude_32(MICRODEGREES));
    grid[5 + 54..5 + 58].copy_from_slice(&(4 * MICRODEGREES as u32).to_be_bytes());
    let packing = Packing {
        template: 0,
        packed_count: POINTS,
        reference: 0.0,
        binary_scale: 0,
        decimal_scale: 0,
        bits: 8,
    };
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("gaussian.grib2");
    let values: Vec<u64> = (0..POINTS as u64).collect();
    let bytes = message(&[
        grid,
        section(4, &[0u8; 29]),
        packing_section(&packing),
        section(6, &[255]),
        section(7, &pack(&values, 8)),
    ]);
    std::fs::write(&path, bytes).unwrap();

    let stored = RasterSrc::from_grib_cells(&path, 1, ValueKind::Categorical).unwrap();
    // columns from 358 to 4 degrees east over the meridian are 2 degrees apart, rows from 3 to 1 north 1 degree
    assert_eq!(stored.geotransform, [-3.0, 2.0, 0.0, 3.5, 0.0, -1.0]);
    assert_values(
        &read_all(&stored.cells).await,
        &values.iter().map(|&value| value as f64).collect::<Vec<_>>(),
    );
    let source = stored.on_square_grid().unwrap();
    assert!((source.grid().base_resolution - 73f64.sqrt() / 5.0).abs() < 1e-12);
}

fn jpeg_2000_message(bits: u8, codestream: &[u8]) -> Vec<u8> {
    let mut packing = packing_section(&Packing {
        template: 40,
        packed_count: POINTS - 1,
        reference: 10.0,
        binary_scale: -1,
        decimal_scale: 1,
        bits,
    });
    // wmo template 5.40 ends with the compression type, 0 for lossless, and its ratio
    packing.extend([0, 255]);
    let section_length = packing.len() as u32;
    packing[..4].copy_from_slice(&section_length.to_be_bytes());
    let all_but_the_first_point = [0, 0x7f, 0xf0];
    message(&[
        grid_section(&Grid {
            template: 0,
            first_lat: MICRODEGREES,
            first_lon: 0,
            scanning_mode: 0,
        }),
        section(4, &[0u8; 29]),
        packing,
        section(6, &all_but_the_first_point),
        section(7, codestream),
    ])
}

#[tokio::test]
async fn jpeg_2000_values_spread_over_the_bitmap_and_a_damaged_codestream_fails() {
    let packed: Vec<i32> = (0..POINTS as i32 - 1).map(|index| index * 300).collect();
    let image =
        excalibur::api::image_from_samples(packed.len() as u32, 1, 1, 12, false, false, &packed)
            .unwrap();
    let codestream = excalibur::encode::encode(&image, &Default::default()).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("jpeg2000.grib2");
    let read = |message: Vec<u8>| {
        std::fs::write(&path, message).unwrap();
        RasterSrc::from_grib(&path, 1, ValueKind::Continuous)
    };
    let value = |packed: i32| f64::from((10.0 + packed as f32 * 0.5) * 0.1);
    let with_hole = |values: Vec<f64>| [vec![f64::NAN], values].concat();

    let source = read(jpeg_2000_message(12, &codestream)).unwrap();
    let expected = packed.iter().map(|&packed| value(packed)).collect();
    assert_values(&read_all(&source).await, &with_hole(expected));

    // fields of one value have zero bits and no codestream
    let source = read(jpeg_2000_message(0, &[])).unwrap();
    let expected = vec![value(0); POINTS - 1];
    assert_values(&read_all(&source).await, &with_hole(expected));

    assert!(read(jpeg_2000_message(12, &codestream[..codestream.len() - 6])).is_err());
    let one_more =
        excalibur::api::image_from_samples(POINTS as u32, 1, 1, 12, false, false, &[0; POINTS]);
    let too_long = excalibur::encode::encode(&one_more.unwrap(), &Default::default()).unwrap();
    let error = read(jpeg_2000_message(12, &too_long))
        .err()
        .unwrap()
        .to_string();
    assert!(error.contains("12 samples for 11 values"), "{error}");
}
