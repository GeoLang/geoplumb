use std::ops::Range;
use std::sync::Arc;

use super::Segments;
use crate::caps::{Dtype, ValueKind};
use crate::element::Source;
use crate::elements::stored_grid::{
    DataVersion, GridArray, GridArraySrc, Packing, StoredBlocks, StoredGrid,
};
use crate::elements::tensor::CLASS_DTYPE;
use crate::spill::Fnv1a;

struct SegmentBlocks {
    segments: Arc<Segments>,
    values: Vec<f64>,
}

impl StoredBlocks for SegmentBlocks {
    fn read_block(&self, subset: &[Range<usize>]) -> Result<Vec<f64>, String> {
        let [rows, columns] = subset else {
            return Err(format!("segments have rows and columns, not {subset:?}"));
        };
        let Segments {
            part_file,
            segment_of_part,
            ..
        } = &*self.segments;
        let parts = part_file
            .read_window(rows, columns)
            .map_err(|e| e.to_string())?;
        Ok(parts
            .into_iter()
            .map(|part| self.values[segment_of_part[part as usize] as usize])
            .collect())
    }
}

fn segment_source(segments: Arc<Segments>, values: Vec<f64>, dtype: Dtype) -> Box<dyn Source> {
    let image = segments.part_file.tiles.image;
    let mut digest = Fnv1a::new();
    for first_pixel in &segments.sums.first_pixels {
        digest.update(&first_pixel.to_le_bytes());
    }
    for value in segments.sums.sums.iter().chain(&values) {
        digest.update(&value.to_le_bytes());
    }
    let identity = format!("segments {image:?} {dtype:?} {:016x}", digest.finish());
    let array = GridArray {
        label: "segments".to_string(),
        grid: StoredGrid {
            columns: image.cols,
            rows: image.rows,
            cell_width: image.pixel_size,
            cell_height: image.pixel_size,
            first_column_x: image.origin_x + image.pixel_size / 2.0,
            first_row_y: image.origin_y - image.pixel_size / 2.0,
            columns_run_west: false,
            rows_run_north: false,
            longitude_turn: None,
        },
        extent: image.bbox(),
        crs: segments.crs.clone(),
        value_kind: ValueKind::Categorical,
        dtype,
        packing: Packing {
            scale_factor: None,
            add_offset: None,
            missing_values: Vec::new(),
        },
        fixed_indices: Vec::new(),
        time_position: None,
        blocks: SegmentBlocks { segments, values },
    };
    Box::new(GridArraySrc::new(
        array,
        None,
        identity,
        DataVersion::InIdentity,
    ))
}

pub fn segment_number_source(segments: Arc<Segments>) -> Box<dyn Source> {
    let values = std::iter::once(f64::NAN)
        .chain((1..=segments.count()).map(|segment| segment as f64))
        .collect();
    segment_source(segments, values, Dtype::U32 { nodata: Some(0) })
}

pub fn segment_class_source(segments: Arc<Segments>, classes: &[u8]) -> Box<dyn Source> {
    let values = std::iter::once(f64::NAN)
        .chain(classes.iter().map(|class| f64::from(*class)))
        .collect();
    segment_source(segments, values, CLASS_DTYPE)
}
