use std::path::Path;

use geoplumb::Crs;
use geoplumb::elements::cog::in_stored_row_order;
use projicio_core::{Coord3d, Transform};
use terrano_core::{CogReader, SampleFormat};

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
            let value = match (sample.is_absent(0), sample.integer_nodata()) {
                (true, Some(nodata)) => nodata,
                _ => sample.to_raster().data()[0],
            };
            Ok(match sample.format() {
                SampleFormat::F32 => (value as f32).to_string(),
                _ => value.to_string(),
            })
        })
        .collect()
}

#[cfg(test)]
mod tests {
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
    fn a_point_on_the_far_edge_reads_the_last_pixel() {
        assert_eq!(pixel_index(0.0, 10), Some(0));
        assert_eq!(pixel_index(9.99, 10), Some(9));
        assert_eq!(pixel_index(10.0, 10), Some(9));
        assert_eq!(pixel_index(10.000_01, 10), Some(9));
        assert_eq!(pixel_index(10.001, 10), None);
        assert_eq!(pixel_index(-0.001, 10), None);
    }
}
