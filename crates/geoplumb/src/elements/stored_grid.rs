use std::ops::Range;
use std::path::PathBuf;
use std::sync::Arc;

use futures::future::BoxFuture;
use terrano_core::{BandedRaster, Raster};

use crate::bands::{RasterBands, narrowed};
use crate::caps::{
    BandDtypes, BandKinds, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, ResRange,
    SetField, ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Source;
use crate::elements::netcdf::{TimeSteps, step_in};
use crate::elements::square_grid::{StoredRaster, served_grid, square_pixel_grid};
use crate::elements::{RasterSrc, file_stamp};
use crate::error::{Error, Result};
use crate::resample::reduce_block;
use crate::window::{Bbox, GridSpec, WindowReq};

pub(crate) const CELL_TOLERANCE: f64 = 1e-3;

pub(crate) const MOST_CELLS_PER_READ: usize = 16 * 1024 * 1024;

#[derive(Debug, Clone, Copy)]
pub(crate) struct StoredGrid {
    pub columns: usize,
    pub rows: usize,
    pub cell_width: f64,
    pub cell_height: f64,
    pub first_column_x: f64,
    pub first_row_y: f64,
    pub columns_run_west: bool,
    pub rows_run_north: bool,
    pub longitude_turn: Option<f64>,
}

pub(crate) const FULL_TURN_DEGREES: f64 = 360.0;

impl StoredGrid {
    fn in_cells_from(&self, extent: &Bbox) -> StoredGrid {
        StoredGrid {
            cell_width: 1.0,
            cell_height: 1.0,
            first_column_x: (self.first_column_x - extent.min_x) / self.cell_width,
            first_row_y: (self.first_row_y - extent.max_y) / self.cell_height,
            longitude_turn: self.longitude_turn.map(|turn| turn / self.cell_width),
            ..*self
        }
    }
}

pub(crate) fn north_up_source(
    values: &[f64],
    grid: &StoredGrid,
    crs: Crs,
    value_kind: ValueKind,
) -> Result<StoredRaster<RasterSrc>> {
    let StoredGrid { columns, rows, .. } = *grid;
    if columns < 2 || rows < 2 {
        return Err(Error::Source(format!(
            "a {columns} by {rows} grid has no cell spacing on one axis"
        )));
    }
    if values.len() != columns * rows {
        return Err(Error::Source(format!(
            "{} values for a {columns} by {rows} grid",
            values.len()
        )));
    }
    let NorthUpLayout {
        first_column,
        west_to_east_columns,
        west_x,
        north_y,
    } = north_up_layout(grid)?;
    let mut north_up = Vec::with_capacity(rows * west_to_east_columns.len());
    for row in 0..rows {
        let stored_row = if grid.rows_run_north {
            rows - 1 - row
        } else {
            row
        };
        for column in &west_to_east_columns {
            let west_to_east = (first_column + column) % columns;
            let stored_column = match grid.columns_run_west {
                true => columns - 1 - west_to_east,
                false => west_to_east,
            };
            north_up.push(values[stored_row * columns + stored_column]);
        }
    }
    let geotransform = [
        west_x - grid.cell_width / 2.0,
        grid.cell_width,
        0.0,
        north_y + grid.cell_height / 2.0,
        0.0,
        -grid.cell_height,
    ];
    let served = served_grid(geotransform);
    let raster = Raster::from_vec(
        west_to_east_columns.len(),
        rows,
        north_up,
        served.pixel_size,
        f64::NAN,
    )?;
    Ok(StoredRaster {
        cells: RasterSrc::new(
            BandedRaster::new(vec![raster])?,
            served.origin_x,
            served.origin_y,
            crs,
            value_kind,
        ),
        geotransform,
    })
}

struct NorthUpLayout {
    first_column: usize,
    west_to_east_columns: Vec<usize>,
    west_x: f64,
    north_y: f64,
}

fn north_up_layout(grid: &StoredGrid) -> Result<NorthUpLayout> {
    let StoredGrid {
        columns,
        rows,
        cell_width,
        cell_height,
        ..
    } = *grid;
    let west_x = match grid.columns_run_west {
        true => grid.first_column_x - (columns - 1) as f64 * cell_width,
        false => grid.first_column_x,
    };
    let north_y = match grid.rows_run_north {
        true => grid.first_row_y + (rows - 1) as f64 * cell_height,
        false => grid.first_row_y,
    };
    let (first_column, west_x) = match grid.longitude_turn.is_some() {
        true => antimeridian_split(west_x, cell_width, columns)?,
        false => (0, west_x),
    };
    let (west_to_east_columns, west_x) = match grid.longitude_turn.is_some() {
        true => antimeridian_wrap(west_x, cell_width, columns),
        false => ((0..columns).collect(), west_x),
    };
    Ok(NorthUpLayout {
        first_column,
        west_to_east_columns,
        west_x,
        north_y,
    })
}

pub(crate) fn north_up_extent(grid: &StoredGrid) -> Result<Bbox> {
    let layout = north_up_layout(grid)?;
    let west_edge = layout.west_x - grid.cell_width / 2.0;
    let north_edge = layout.north_y + grid.cell_height / 2.0;
    Ok(Bbox::new(
        west_edge,
        north_edge - grid.rows as f64 * grid.cell_height,
        west_edge + layout.west_to_east_columns.len() as f64 * grid.cell_width,
        north_edge,
    ))
}

fn antimeridian_wrap(west_x: f64, cell_size: f64, columns: usize) -> (Vec<usize>, f64) {
    let tolerance = CELL_TOLERANCE * cell_size;
    let mut west_to_east: Vec<usize> = (0..columns).collect();
    let global = (columns as f64 * cell_size - 360.0).abs() <= tolerance;
    let west_edge = west_x - cell_size / 2.0;
    // without the repeated column a pixel between the last centre and 180 reads its neighbour cell
    if global && west_edge < -180.0 - tolerance {
        west_to_east.push(0);
        return (west_to_east, west_x);
    }
    if global && west_edge > -180.0 + tolerance {
        west_to_east.insert(0, columns - 1);
        return (west_to_east, west_x - cell_size);
    }
    (west_to_east, west_x)
}

fn antimeridian_split(west_x: f64, cell_size: f64, columns: usize) -> Result<(usize, f64)> {
    let tolerance = CELL_TOLERANCE * cell_size;
    let east_x = west_x + (columns - 1) as f64 * cell_size;
    if east_x <= 180.0 + tolerance {
        return Ok((0, west_x));
    }
    if west_x >= 180.0 - tolerance {
        return Ok((0, west_x - 360.0));
    }
    let span = columns as f64 * cell_size;
    if (span - 360.0).abs() > tolerance {
        return Err(Error::Source(format!(
            "longitudes {west_x} to {east_x} cross 180 without covering the globe"
        )));
    }
    let first_column = ((180.0 - west_x) / cell_size - CELL_TOLERANCE).ceil() as usize;
    Ok((
        first_column,
        west_x + first_column as f64 * cell_size - 360.0,
    ))
}

pub(crate) struct Packing {
    pub scale_factor: Option<f64>,
    pub add_offset: Option<f64>,
    pub missing_values: Vec<f64>,
}

impl Packing {
    pub(crate) fn with_missing_values_as_f32(mut self) -> Packing {
        // netcdf and zarr attributes can be doubles beside float cells, and the float nearest to 1e20 is not 1e20
        for value in &mut self.missing_values {
            *value = f64::from(*value as f32);
        }
        self
    }

    fn unpack(&self, raw: f64) -> f64 {
        if raw.is_nan() || self.missing_values.contains(&raw) {
            return f64::NAN;
        }
        raw * self.scale_factor.unwrap_or(1.0) + self.add_offset.unwrap_or(0.0)
    }
}

pub trait StoredBlocks: Send + Sync + 'static {
    fn read_block(&self, subset: &[Range<usize>]) -> core::result::Result<Vec<f64>, String>;
}

pub(crate) struct GridArray<B> {
    pub label: String,
    pub blocks: B,
    pub grid: StoredGrid,
    pub extent: Bbox,
    pub crs: Crs,
    pub value_kind: ValueKind,
    pub dtype: Dtype,
    pub packing: Packing,
    pub fixed_indices: Vec<usize>,
    pub time_position: Option<usize>,
}

pub(crate) enum DataVersion {
    FileStamp(PathBuf),
    InIdentity,
    Unknown,
}

pub struct GridArraySrc<B> {
    array: Arc<GridArray<B>>,
    time: Option<TimeSteps>,
    identity: String,
    data_version: DataVersion,
}

impl<B: StoredBlocks> GridArraySrc<B> {
    pub(crate) fn new(
        array: GridArray<B>,
        time: Option<TimeSteps>,
        identity: String,
        data_version: DataVersion,
    ) -> GridArraySrc<B> {
        GridArraySrc {
            array: Arc::new(array),
            time,
            identity,
            data_version,
        }
    }

    pub(crate) fn stored(
        mut array: GridArray<B>,
        time: Option<TimeSteps>,
        identity: String,
        data_version: DataVersion,
    ) -> StoredRaster<GridArraySrc<B>> {
        let (grid, extent) = (array.grid, array.extent);
        let geotransform = [
            extent.min_x,
            grid.cell_width,
            0.0,
            extent.max_y,
            0.0,
            -grid.cell_height,
        ];
        if square_pixel_grid(geotransform).is_err() {
            array.grid = grid.in_cells_from(&extent);
            let columns = (extent.width() / grid.cell_width).round();
            array.extent = Bbox::new(0.0, -(grid.rows as f64), columns, 0.0);
        }
        StoredRaster {
            cells: GridArraySrc::new(array, time, identity, data_version),
            geotransform,
        }
    }

    pub fn step_instants_ms(&self) -> Vec<i64> {
        self.time
            .iter()
            .flat_map(|time| time.instants_ms.iter().copied().flatten())
            .collect()
    }
}

impl<B: StoredBlocks> Source for GridArraySrc<B> {
    fn identity(&self) -> String {
        match &self.data_version {
            DataVersion::FileStamp(path) => format!("{} {}", self.identity, file_stamp(path)),
            DataVersion::InIdentity | DataVersion::Unknown => self.identity.clone(),
        }
    }

    fn identity_names_data_version(&self) -> bool {
        !matches!(self.data_version, DataVersion::Unknown)
    }

    fn constraint(&self) -> Constraint {
        let array = &self.array;
        Constraint::Produces(CapsSet::one(CapsPattern::Raster(RasterPattern {
            dtypes: SetField::one(BandDtypes::from(array.dtype)),
            bands: SetField::one(1),
            crs: SetField::one(array.crs.clone()),
            resolution: ResRange::at_least(array.grid.cell_width),
            chunk_px: SetField::Any,
            value_kinds: SetField::one(BandKinds::from(array.value_kind)),
            masked: SetField::one(false),
        })))
    }

    fn grid(&self) -> GridSpec {
        GridSpec {
            origin_x: self.array.extent.min_x,
            origin_y: self.array.extent.max_y,
            base_resolution: self.array.grid.cell_width,
            chunk_px: 256,
            chunk_px_halving_levels: 0,
        }
    }

    fn extent(&self) -> Option<Bbox> {
        Some(self.array.extent)
    }

    fn data_bounds(&self) -> Option<Bbox> {
        // stored_column reads a longitude 360 degrees east or west, so windows past the extent hold data
        match self.array.grid.longitude_turn {
            Some(_) => None,
            None => self.extent(),
        }
    }

    fn time_varying(&self) -> bool {
        self.time.is_some()
    }

    fn read<'a>(&'a self, req: &'a WindowReq) -> BoxFuture<'a, Result<Chunk>> {
        let array = self.array.clone();
        let req = *req;
        let step = match &self.time {
            None => Some(0),
            Some(time) => step_in(&time.instants_ms, req.time.unwrap_or(time.datetime)),
        };
        Box::pin(async move {
            crate::engine::offload(move || array.read_window(&req, step).map(Chunk::Raster)).await
        })
    }
}

impl<B: StoredBlocks> GridArray<B> {
    fn read_window(&self, req: &WindowReq, step: Option<usize>) -> Result<RasterChunk> {
        let columns = (req.bbox.width() / req.resolution).round() as usize;
        let rows = (req.bbox.height() / req.resolution).round() as usize;
        let values = match step {
            None => vec![f64::NAN; columns * rows],
            Some(step) => self.window_values(req, step, columns, rows)?,
        };
        let band = narrowed(self.dtype, columns, rows, req.resolution, values)?;
        Ok(RasterChunk {
            bands: RasterBands::new(vec![band])?,
            bbox: req.bbox,
            resolution: req.resolution,
            crs: self.crs.clone(),
        })
    }

    fn window_values(
        &self,
        req: &WindowReq,
        step: usize,
        columns: usize,
        rows: usize,
    ) -> Result<Vec<f64>> {
        let factor = (req.resolution / self.grid.cell_width).round().max(1.0) as usize;
        let fine_cell = req.resolution / factor as f64;
        let centre = |fine: usize| (fine as f64 + 0.5) * fine_cell;
        let stored_columns = stored_under(columns, factor, |fine| {
            stored_column(&self.grid, req.bbox.min_x + centre(fine))
        });
        let stored_rows = stored_under(rows, factor, |fine| {
            stored_row(&self.grid, req.bbox.max_y - centre(fine))
        });
        let column_runs = contiguous_runs(&stored_columns);
        let columns_read: usize = column_runs.iter().map(Range::len).sum();
        let column_slots: Vec<Vec<(usize, usize)>> = stored_columns
            .iter()
            .map(|under| {
                under
                    .iter()
                    .map(|column| {
                        let run = column_runs
                            .iter()
                            .position(|run| run.contains(column))
                            .expect("every stored column is in a run");
                        (run, column - column_runs[run].start)
                    })
                    .collect()
            })
            .collect();

        let mut values = Vec::with_capacity(columns * rows);
        let mut under_pixel = Vec::new();
        for group in row_groups(&stored_rows, columns_read, MOST_CELLS_PER_READ) {
            let row_span = row_span(&stored_rows[group.clone()]);
            let blocks = column_runs
                .iter()
                .map(|run| self.unpacked_block(step, &row_span, run, fine_cell))
                .collect::<Result<Vec<Vec<f64>>>>()?;
            for rows_under in &stored_rows[group] {
                for columns_under in &column_slots {
                    under_pixel.clear();
                    for row in rows_under {
                        for &(run, offset) in columns_under {
                            let width = column_runs[run].len();
                            under_pixel.push(blocks[run][(row - row_span.start) * width + offset]);
                        }
                    }
                    let value = match factor {
                        1 => under_pixel.first().copied(),
                        _ => {
                            under_pixel.retain(|value| value.is_finite());
                            reduce_block(self.value_kind, &mut under_pixel)
                        }
                    };
                    values.push(value.unwrap_or(f64::NAN));
                }
            }
        }
        Ok(values)
    }

    fn unpacked_block(
        &self,
        step: usize,
        rows: &Range<usize>,
        columns: &Range<usize>,
        cell_size: f64,
    ) -> Result<Vec<f64>> {
        if rows.is_empty() {
            return Ok(Vec::new());
        }
        let unpacked = self
            .read_block(step, rows, columns)?
            .into_iter()
            .map(|raw| self.packing.unpack(raw))
            .collect();
        let band = narrowed(self.dtype, columns.len(), rows.len(), cell_size, unpacked)?;
        Ok(band.to_raster()?.into_owned().into_data())
    }

    fn read_block(
        &self,
        step: usize,
        rows: &Range<usize>,
        columns: &Range<usize>,
    ) -> Result<Vec<f64>> {
        let mut subset: Vec<Range<usize>> = self
            .fixed_indices
            .iter()
            .map(|&index| index..index + 1)
            .collect();
        if let Some(position) = self.time_position {
            subset[position] = step..step + 1;
        }
        subset.push(rows.clone());
        subset.push(columns.clone());
        self.blocks
            .read_block(&subset)
            .map_err(|e| Error::Source(format!("{}: {e}", self.label)))
    }
}

fn stored_index(first: f64, step: f64, count: usize, coordinate: f64) -> Option<usize> {
    let index = ((coordinate - first) / step).round();
    (index >= 0.0 && index < count as f64).then_some(index as usize)
}

fn stored_column(grid: &StoredGrid, x: f64) -> Option<usize> {
    let step = match grid.columns_run_west {
        true => -grid.cell_width,
        false => grid.cell_width,
    };
    let at = |x: f64| stored_index(grid.first_column_x, step, grid.columns, x);
    let Some(turn) = grid.longitude_turn else {
        return at(x);
    };
    at(x).or_else(|| at(x + turn)).or_else(|| at(x - turn))
}

fn stored_row(grid: &StoredGrid, y: f64) -> Option<usize> {
    let step = match grid.rows_run_north {
        true => grid.cell_height,
        false => -grid.cell_height,
    };
    stored_index(grid.first_row_y, step, grid.rows, y)
}

fn stored_under(
    pixels: usize,
    factor: usize,
    stored: impl Fn(usize) -> Option<usize>,
) -> Vec<Vec<usize>> {
    (0..pixels)
        .map(|pixel| {
            (pixel * factor..(pixel + 1) * factor)
                .filter_map(&stored)
                .collect()
        })
        .collect()
}

fn row_span(stored_rows: &[Vec<usize>]) -> Range<usize> {
    let rows = || stored_rows.iter().flatten().copied();
    match (rows().min(), rows().max()) {
        (Some(first), Some(last)) => first..last + 1,
        _ => 0..0,
    }
}

fn row_groups(
    stored_rows: &[Vec<usize>],
    columns_read: usize,
    most_cells: usize,
) -> Vec<Range<usize>> {
    let mut groups: Vec<Range<usize>> = Vec::new();
    for row in 0..stored_rows.len() {
        match groups.last_mut() {
            Some(group)
                if row_span(&stored_rows[group.start..row + 1]).len() * columns_read
                    <= most_cells =>
            {
                group.end = row + 1;
            }
            _ => groups.push(row..row + 1),
        }
    }
    groups
}

fn contiguous_runs(indices: &[Vec<usize>]) -> Vec<Range<usize>> {
    let mut sorted: Vec<usize> = indices.iter().flatten().copied().collect();
    sorted.sort_unstable();
    sorted.dedup();
    let mut runs: Vec<Range<usize>> = Vec::new();
    for index in sorted {
        match runs.last_mut() {
            Some(run) if run.end == index => run.end += 1,
            _ => runs.push(index..index + 1),
        }
    }
    runs
}

#[cfg(test)]
mod tests {
    use super::*;

    struct RowTimesTenPlusColumn;

    impl StoredBlocks for RowTimesTenPlusColumn {
        fn read_block(&self, subset: &[Range<usize>]) -> core::result::Result<Vec<f64>, String> {
            let (rows, columns) = (subset[0].clone(), subset[1].clone());
            Ok(rows
                .flat_map(|row| {
                    columns
                        .clone()
                        .map(move |column| (row * 10 + column) as f64)
                })
                .collect())
        }
    }

    fn eight_by_eight_cells_of_a_hundredth_degree() -> GridArray<RowTimesTenPlusColumn> {
        GridArray {
            label: "test".into(),
            blocks: RowTimesTenPlusColumn,
            grid: StoredGrid {
                columns: 8,
                rows: 8,
                cell_width: 0.01,
                cell_height: 0.01,
                first_column_x: 0.005,
                first_row_y: -0.005,
                columns_run_west: false,
                rows_run_north: false,
                longitude_turn: None,
            },
            extent: Bbox::new(0.0, -0.08, 0.08, 0.0),
            crs: Crs::wgs84(),
            value_kind: ValueKind::Continuous,
            dtype: Dtype::F64,
            packing: Packing {
                scale_factor: None,
                add_offset: None,
                missing_values: Vec::new(),
            },
            fixed_indices: Vec::new(),
            time_position: None,
        }
    }

    fn values_of(bbox: Bbox, resolution: f64) -> Vec<f64> {
        let request = WindowReq {
            bbox,
            resolution,
            time: None,
        };
        let chunk = eight_by_eight_cells_of_a_hundredth_degree()
            .read_window(&request, Some(0))
            .unwrap();
        chunk.bands.bands()[0]
            .to_raster()
            .unwrap()
            .into_owned()
            .into_data()
    }

    #[test]
    fn a_tile_of_the_world_over_a_small_fine_grid_is_the_mean_of_the_grid() {
        // the 256 pixel tile is 32768 cells of this grid on each side, 8.6 GB as f64
        let values = values_of(Bbox::new(-163.84, -163.84, 163.84, 163.84), 1.28);

        let finite: Vec<f64> = values.iter().copied().filter(|v| v.is_finite()).collect();
        assert_eq!(values.len(), 256 * 256);
        assert_eq!(finite, [38.5]);
    }

    #[test]
    fn each_coarse_pixel_is_the_mean_of_the_cells_under_it() {
        let values = values_of(Bbox::new(0.0, -0.08, 0.08, 0.0), 0.04);

        assert_eq!(values, [16.5, 20.5, 56.5, 60.5]);
    }

    #[test]
    fn rows_are_read_in_groups_under_the_cell_limit() {
        let stored_rows: Vec<Vec<usize>> = (0..6).map(|row| vec![row * 2, row * 2 + 1]).collect();

        assert_eq!(row_groups(&stored_rows, 10, 40), [0..2, 2..4, 4..6]);
        assert_eq!(row_groups(&stored_rows, 10, 1000).len(), 1);
        assert_eq!(row_groups(&stored_rows, 100, 40).len(), 6);
    }
}
