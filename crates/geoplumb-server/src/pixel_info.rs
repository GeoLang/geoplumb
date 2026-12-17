use std::fmt::Display;
use std::path::Path;

use geoplumb::Crs;
use geoplumb::elements::cog::in_stored_row_order;
use projicio_core::{Coord3d, Transform};
use terrano_core::{CogReader, Complex, TypedBand};

pub enum PointCoordinates {
    PixelLine,
    FileCrs,
    Crs(String),
}

// gdallocationinfo counts a point up to 1e-5 pixels past the right or bottom edge as in the last pixel
const EDGE_TOLERANCE: f64 = 1e-5;

fn pixel_index(position: f64, size: usize) -> Option<usize> {
    let size = size as f64;
    if position < 0.0 || position > size + EDGE_TOLERANCE {
        return None;
    }
    Some(position.floor().min(size - 1.0) as usize)
}

fn complex_text<T: Display>(value: Complex<T>) -> String {
    // gdallocationinfo writes a plus before a negative imaginary part too
    format!("{}+{}i", value.real, value.imaginary)
}

fn cell_text(sample: &TypedBand) -> Result<String, terrano_core::Error> {
    Ok(match sample {
        TypedBand::I64 { samples, .. } => samples.values()[0].to_string(),
        TypedBand::U64 { samples, .. } => samples.values()[0].to_string(),
        TypedBand::CI16 { samples, .. } => complex_text(samples.values()[0]),
        TypedBand::CI32 { samples, .. } => complex_text(samples.values()[0]),
        TypedBand::CF32 { samples, .. } => complex_text(samples.values()[0]),
        TypedBand::CF64 { samples, .. } => complex_text(samples.values()[0]),
        TypedBand::F32(samples) => samples.values()[0].to_string(),
        fits_f64 => match fits_f64.declared_nodata() {
            Some(nodata) if fits_f64.is_absent(0) => nodata.to_string(),
            _ => fits_f64.to_raster()?.data()[0].to_string(),
        },
    })
}

pub fn pixel_values(
    path: &Path,
    (x, y): (f64, f64),
    coordinates: PointCoordinates,
    bands: Option<&[usize]>,
) -> Result<Vec<String>, String> {
    let in_file = |message: String| format!("{}: {message}", path.display());
    let file = std::fs::File::open(path).map_err(|e| in_file(e.to_string()))?;
    let reader = CogReader::open(file).map_err(|e| in_file(e.to_string()))?;
    let reader = match coordinates {
        // gdallocationinfo counts lines in the file
        PointCoordinates::PixelLine => in_stored_row_order(reader),
        PointCoordinates::FileCrs | PointCoordinates::Crs(_) => reader,
    };
    let meta = reader.meta().map_err(|e| in_file(e.to_string()))?;
    let (x, y) = match &coordinates {
        PointCoordinates::Crs(text) => {
            let from = Crs::parse(text).map_err(|e| e.to_string())?;
            let to = Crs::from_geo_keys(&meta.geo_keys).map_err(|e| in_file(e.to_string()))?;
            let transform = Transform::new(&from.transform_input(), &to.transform_input())
                .map_err(|e| format!("projicio cannot convert {from} to {to}: {e}"))?;
            let point = transform
                .convert(Coord3d::new(x, y, 0.0))
                .map_err(|e| format!("{x}, {y} in {from}: {e}"))?;
            (point.x, point.y)
        }
        PointCoordinates::PixelLine | PointCoordinates::FileCrs => (x, y),
    };
    let (pixel, line) = match coordinates {
        PointCoordinates::PixelLine => (x, y),
        PointCoordinates::FileCrs | PointCoordinates::Crs(_) => (
            (x - meta.origin_x) / meta.pixel_width,
            (meta.origin_y - y) / meta.pixel_height,
        ),
    };
    let base = &reader.levels()[0];
    let (Some(column), Some(row)) = (
        pixel_index(pixel, base.width),
        pixel_index(line, base.height),
    ) else {
        return Err(in_file(format!(
            "pixel {pixel}, line {line} is off the {} x {} pixel file",
            base.width, base.height
        )));
    };
    let samples = reader
        .read_window_typed(0, column, row, 1, 1)
        .map_err(|e| in_file(e.to_string()))?;
    let all_bands: Vec<usize> = (1..=samples.len()).collect();
    bands
        .unwrap_or(&all_bands)
        .iter()
        .map(|&band| {
            let sample = band
                .checked_sub(1)
                .and_then(|index| samples.get(index))
                .ok_or_else(|| {
                    in_file(format!(
                        "band {band} is not one of the file's bands 1 to {}",
                        samples.len()
                    ))
                })?;
            cell_text(sample).map_err(|e| in_file(e.to_string()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use terrano_core::SampleGrid;

    use super::*;

    #[test]
    fn a_line_of_a_south_up_file_is_counted_as_the_file_stores_it() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../geoplumb/tests/vrt_fixture/south_up.tif");
        let value = |point, coordinates| {
            pixel_values(&file, point, coordinates, None)
                .unwrap()
                .concat()
        };
        // gdallocationinfo -valonly south_up.tif 1 0
        assert_eq!(value((1.0, 0.0), PointCoordinates::PixelLine), "2");
        // gdallocationinfo -valonly -geoloc south_up.tif 500015 5000005
        assert_eq!(
            value((500_015.0, 5_000_005.0), PointCoordinates::FileCrs),
            "2"
        );
    }

    #[test]
    fn cells_past_f64_print_every_digit_and_complex_cells_as_gdal_lays_them_out() {
        let nodata = None;
        let samples = SampleGrid::new(1, 1, 1.0, vec![i64::MAX - 1]).unwrap();
        let integer = cell_text(&TypedBand::I64 { samples, nodata }).unwrap();
        assert_eq!(integer, "9223372036854775806");
        let value = Complex {
            real: 0.1f32,
            imaginary: -2.0,
        };
        let samples = SampleGrid::new(1, 1, 1.0, vec![value]).unwrap();
        let nodata = None;
        let complex = cell_text(&TypedBand::CF32 { samples, nodata }).unwrap();
        assert_eq!(complex, "0.1+-2i");
    }

    #[test]
    fn a_point_on_the_far_edge_reads_the_last_pixel() {
        assert_eq!(pixel_index(0.0, 10), Some(0));
        assert_eq!(pixel_index(9.99, 10), Some(9));
        assert_eq!(pixel_index(10.0, 10), Some(9));
        assert_eq!(pixel_index(10.000_01, 10), Some(9));
        assert_eq!(pixel_index(10.001, 10), None);
        assert_eq!(pixel_index(-0.001, 10), None);
    }
}
