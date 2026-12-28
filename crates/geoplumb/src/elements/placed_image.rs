use std::collections::BTreeSet;
use std::sync::Mutex;

use terrano_core::{CogReader, RangeRead, TypedBand};

use crate::caps::{BandKinds, Crs, ValueKind};
use crate::elements::cog::{CogGrid, CogRead, band_count, cog_dtype, pixel_grid, read_chunk};
use crate::elements::stac::{Reprojection, on_asset_grid, read_resampled, read_warped};
use crate::error::{Error, Result};
use crate::export::ExportGrid;
use crate::window::{Bbox, WindowReq};

pub struct PlacedImage<R: RangeRead> {
    reader: CogReader<R>,
    grid_crs: Crs,
    reprojection: Option<Reprojection>,
}

impl<R: RangeRead> PlacedImage<R> {
    pub fn open(bytes: R, grid_crs: &Crs) -> Result<PlacedImage<R>> {
        let reader = CogReader::open(bytes)?;
        pixel_grid(&reader)?;
        cog_dtype(&reader, None)?;
        let bands = band_count(&reader)?;
        if bands != 1 {
            return Err(Error::Source(format!(
                "the image file has {bands} bands, and one is read"
            )));
        }
        let crs = Crs::from_geo_keys(reader.geo_keys())?;
        Ok(PlacedImage {
            reprojection: match crs == *grid_crs {
                true => None,
                false => Some(Reprojection::new(grid_crs, crs)?),
            },
            reader,
            grid_crs: grid_crs.clone(),
        })
    }

    pub fn marks_absent_cells(&self) -> Result<bool> {
        cog_dtype(&self.reader, None).map(|dtype| dtype.marks_absent_cells())
    }

    pub fn corner_on_the_grid_crs(&self) -> Result<Option<(f64, f64)>> {
        let meta = self.reader.meta()?;
        Ok(self
            .reprojection
            .is_none()
            .then_some((meta.origin_x, meta.origin_y)))
    }

    pub fn read(
        &self,
        window: &ExportGrid,
        whole_area: &Bbox,
        value_kind: ValueKind,
    ) -> Result<TypedBand> {
        let req = WindowReq {
            bbox: window.bbox(),
            resolution: window.pixel_size,
            time: None,
        };
        let reader = &self.reader;
        let value_kinds = BandKinds::from(value_kind);
        let crs = self.grid_crs.clone();
        let chunk = match &self.reprojection {
            Some(reprojection) => {
                read_warped(reader, &req, reprojection, &crs, whole_area, &value_kinds)?
            }
            None => {
                let meta = reader.meta()?;
                let pixels_per_cell = req.resolution / meta.pixel_width;
                let is_whole = pixels_per_cell >= 1.0 && pixels_per_cell.fract() == 0.0;
                if is_whole && on_asset_grid(reader, meta, &req) {
                    let grid = CogGrid::in_crs_units(meta.origin_x, meta.origin_y);
                    read_chunk(reader, &req, grid, crs, &value_kinds, CogRead::Typed(None))?
                } else {
                    read_resampled(reader, &req, crs, &value_kinds)?
                }
            }
        };
        Ok(chunk
            .bands
            .into_bands()
            .pop()
            .expect("open checks the image has one band"))
    }
}

const BLOCKS_NOT_READ: &str = "the blocks are listed and not read";

struct ListedRanges<'a> {
    start_of_file: &'a [u8],
    blocks: Mutex<BTreeSet<(u64, u64)>>,
}

impl RangeRead for &ListedRanges<'_> {
    fn read_range(
        &self,
        offset: u64,
        len: u64,
    ) -> core::result::Result<Vec<u8>, terrano_core::Error> {
        self.start_of_file.read_range(offset, len)
    }

    // CogReader reads its header through read_range and its blocks through read_ranges
    fn read_ranges(
        &self,
        ranges: &[(u64, u64)],
    ) -> core::result::Result<Vec<Vec<u8>>, terrano_core::Error> {
        self.blocks.lock().unwrap().extend(ranges);
        Err(terrano_core::Error::Format(BLOCKS_NOT_READ.into()))
    }
}

pub fn ranges_of_blocks(
    start_of_file: &[u8],
    grid_crs: &Crs,
    windows: impl IntoIterator<Item = ExportGrid>,
    whole_area: &Bbox,
    value_kind: ValueKind,
) -> Result<Vec<(u64, u64)>> {
    let listed = ListedRanges {
        start_of_file,
        blocks: Mutex::default(),
    };
    let image = PlacedImage::open(&listed, grid_crs)?;
    for window in windows {
        match image.read(&window, whole_area, value_kind) {
            Ok(_) => {}
            Err(Error::Terrano(terrano_core::Error::Format(reason)))
                if reason.contains(BLOCKS_NOT_READ) => {}
            Err(error) => return Err(error),
        }
    }
    drop(image);
    Ok(listed.blocks.into_inner().unwrap().into_iter().collect())
}
