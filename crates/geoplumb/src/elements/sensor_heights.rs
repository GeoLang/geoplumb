use std::collections::hash_map::Entry;
use std::collections::{BTreeSet, HashMap};
use std::ops::Range;
use std::sync::{Arc, Mutex};

use futures::executor::block_on;
use projicio_core::Coord3d;
use projicio_core::iso19111;
use projicio_core::iso19111::authority_factory::create_coordinate_reference_system;
use projicio_core::operation_factory::{
    CandidateOperation, CrsToCrsOptions, GridAvailabilityUse, crs_to_crs_operations,
    operations_with_known_grids_available,
};

use crate::chunk::RasterChunk;
use crate::element::Source;
use crate::elements::antimeridian::split_at_antimeridian;
use crate::elements::proj_grids::proj_grid_versions;
use crate::elements::reproject::converted;
use crate::elements::rpc::{apply_geotransform, inverted_geotransform};
use crate::error::{Error, Result};
use crate::window::{Bbox, ChunkKey, GridSpec, WindowReq};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DemInterpolation {
    Near,
    Bilinear,
    Cubic,
}

#[derive(Debug, Clone)]
pub struct DemGrid {
    pub geotransform: [f64; 6],
    pub columns: usize,
    pub rows: usize,
}

impl DemGrid {
    pub fn of_source(source: &dyn Source) -> Result<DemGrid> {
        let grid = source.grid();
        let extent = source.extent().ok_or_else(|| {
            Error::Source("a DEM source must report its extent to be read for heights".to_string())
        })?;
        let resolution = grid.base_resolution;
        let cells_from_origin = [
            (extent.min_x - grid.origin_x) / resolution,
            (grid.origin_y - extent.max_y) / resolution,
        ];
        // DemWindow::from_chunk places chunk cells by rounding, which shifts every cell of a DEM whose corner is off its grid
        if cells_from_origin
            .iter()
            .any(|cells| (cells - cells.round()).abs() > 1e-6)
        {
            return Err(Error::Source(format!(
                "the DEM extent {extent:?} does not start on a cell of its grid at ({}, {}) with resolution {resolution}",
                grid.origin_x, grid.origin_y
            )));
        }
        Ok(DemGrid {
            geotransform: [
                extent.min_x,
                resolution,
                0.0,
                extent.max_y,
                0.0,
                -resolution,
            ],
            columns: (extent.width() / resolution).round() as usize,
            rows: (extent.height() / resolution).round() as usize,
        })
    }

    fn at_level(&self, source_grid: &GridSpec, level: i8) -> DemGrid {
        let base = self.geotransform[1];
        let resolution = source_grid.resolution_at(level);
        let cells_per_cell = resolution / base;
        let covered = |cells_from_origin: f64, count: usize| {
            let first = (cells_from_origin.round() / cells_per_cell).floor();
            let end = ((cells_from_origin.round() + count as f64) / cells_per_cell).ceil();
            (first, (end - first) as usize)
        };
        let (first_column, columns) = covered(
            (self.geotransform[0] - source_grid.origin_x) / base,
            self.columns,
        );
        let (first_row, rows) = covered(
            (source_grid.origin_y - self.geotransform[3]) / base,
            self.rows,
        );
        DemGrid {
            geotransform: [
                source_grid.origin_x + first_column * resolution,
                resolution,
                0.0,
                source_grid.origin_y - first_row * resolution,
                0.0,
                -resolution,
            ],
            columns,
            rows,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DemOptions {
    pub interpolation: DemInterpolation,
    pub missing_value: Option<f64>,
    pub height: f64,
    pub height_scale: f64,
}

pub trait DemCells {
    fn cell(&self, column: usize, row: usize) -> Result<f64>;
}

pub struct DemWindow {
    columns: Range<usize>,
    rows: Range<usize>,
    cells: Vec<f64>,
}

impl DemWindow {
    pub fn new(columns: Range<usize>, rows: Range<usize>, cells: Vec<f64>) -> Result<Self> {
        if cells.len() != columns.len() * rows.len() {
            return Err(Error::Source(format!(
                "a DEM window of columns {columns:?} and rows {rows:?} has {} cells, not {}",
                cells.len(),
                columns.len() * rows.len()
            )));
        }
        Ok(DemWindow {
            columns,
            rows,
            cells,
        })
    }

    pub fn from_chunk(chunk: &RasterChunk, grid: &DemGrid) -> Result<Self> {
        let resolution = grid.geotransform[1];
        if chunk.resolution != resolution {
            return Err(Error::Source(format!(
                "a DEM chunk at resolution {} holds no cells of a DEM at resolution {resolution}",
                chunk.resolution
            )));
        }
        let band = chunk.bands.band(0).ok_or_else(|| {
            Error::Source("a DEM chunk needs a band to read heights from".to_string())
        })?;
        let values = band.to_raster()?;
        let first_column = ((chunk.bbox.min_x - grid.geotransform[0]) / resolution).round() as i64;
        let first_row = ((grid.geotransform[3] - chunk.bbox.max_y) / resolution).round() as i64;
        let inside = |first: i64, length: usize, limit: usize| {
            first.clamp(0, limit as i64) as usize
                ..(first + length as i64).clamp(0, limit as i64) as usize
        };
        let columns = inside(first_column, chunk.width(), grid.columns);
        let rows = inside(first_row, chunk.height(), grid.rows);
        let width = chunk.width();
        let cells = rows
            .clone()
            .flat_map(|row| columns.clone().map(move |column| (column, row)))
            .map(|(column, row)| {
                let index = (row as i64 - first_row) as usize * width
                    + (column as i64 - first_column) as usize;
                match band.is_absent(index) {
                    true => f64::NAN,
                    false => values.data()[index],
                }
            })
            .collect();
        DemWindow::new(columns, rows, cells)
    }
}

impl DemCells for DemWindow {
    fn cell(&self, column: usize, row: usize) -> Result<f64> {
        if !self.columns.contains(&column) || !self.rows.contains(&row) {
            return Err(Error::Source(format!(
                "the DEM window of columns {:?} and rows {:?} has no cell at column {column}, row {row}",
                self.columns, self.rows
            )));
        }
        let index = (row - self.rows.start) * self.columns.len() + column - self.columns.start;
        Ok(self.cells[index])
    }
}

impl DemCells for Vec<DemWindow> {
    fn cell(&self, column: usize, row: usize) -> Result<f64> {
        let holding = self
            .iter()
            .find(|window| window.columns.contains(&column) && window.rows.contains(&row));
        match holding {
            Some(window) => window.cell(column, row),
            None => {
                let windows: Vec<_> = self
                    .iter()
                    .map(|window| (&window.columns, &window.rows))
                    .collect();
                Err(Error::Source(format!(
                    "the DEM windows of columns and rows {windows:?} have no cell at column {column}, row {row}"
                )))
            }
        }
    }
}

pub struct SourceDemCells<'a> {
    source: &'a dyn Source,
    grid: DemGrid,
    windows: Mutex<HashMap<(i64, i64), DemWindow>>,
}

impl<'a> SourceDemCells<'a> {
    pub fn new(source: &'a dyn Source) -> Result<Self> {
        Ok(SourceDemCells {
            source,
            grid: DemGrid::of_source(source)?,
            windows: Mutex::new(HashMap::new()),
        })
    }

    pub fn grid(&self) -> &DemGrid {
        &self.grid
    }
}

impl DemCells for SourceDemCells<'_> {
    fn cell(&self, column: usize, row: usize) -> Result<f64> {
        let source_grid = self.source.grid();
        let resolution = self.grid.geotransform[1];
        let x = self.grid.geotransform[0] + (column as f64 + 0.5) * resolution;
        let y = self.grid.geotransform[3] - (row as f64 + 0.5) * resolution;
        let chunk_size = source_grid.chunk_ground_size(0);
        let key = ChunkKey {
            level: 0,
            ix: ((x - source_grid.origin_x) / chunk_size).floor() as i64,
            iy: ((source_grid.origin_y - y) / chunk_size).floor() as i64,
            time: None,
        };
        let mut windows = self.windows.lock().unwrap();
        if let Entry::Vacant(vacant) = windows.entry((key.ix, key.iy)) {
            let request = WindowReq {
                bbox: source_grid.chunk_bbox(key),
                resolution,
                time: None,
            };
            // output_grid runs inside Engine::new, which is synchronous
            let chunk = block_on(self.source.read(&request))?;
            vacant.insert(DemWindow::from_chunk(chunk.raster()?, &self.grid)?);
        }
        windows[&(key.ix, key.iy)].cell(column, row)
    }
}

pub struct Dem {
    pub(crate) grid: DemGrid,
    pub(crate) options: DemOptions,
    to_pixel_line: [f64; 6],
    from_wgs84: Option<Arc<projicio_core::Transform>>,
    metres_per_vertical_unit: f64,
}

pub(crate) enum HeightLookup {
    Found(f64),
    Missed { dem_pixel: f64, dem_line: f64 },
}

struct BilinearCells {
    values: [f64; 4],
    column_fraction: f64,
    row_fraction: f64,
}

impl BilinearCells {
    fn interpolated(&self) -> f64 {
        let [top_left, top_right, bottom_left, bottom_right] = self.values;
        let (column_fraction, row_fraction) = (self.column_fraction, self.row_fraction);
        let top = top_left * (1.0 - column_fraction) + top_right * column_fraction;
        let bottom = bottom_left * (1.0 - column_fraction) + bottom_right * column_fraction;
        top * (1.0 - row_fraction) + bottom * row_fraction
    }
}

fn metres_per_vertical_unit(dem_crs: &iso19111::Crs) -> f64 {
    dem_crs
        .extract_vertical_crs()
        .and_then(|vertical| {
            let axis = vertical.coordinate_system().axes.first()?;
            Some(axis.unit.conversion_to_si)
        })
        .unwrap_or(1.0)
}

fn wgs84_of_heights(dem_crs: &iso19111::Crs) -> &'static str {
    // gdal's GDALRPCOpenDEM starts from EPSG:4979 when the DEM CRS has a vertical part, so heights go through it too
    match dem_crs {
        iso19111::Crs::Compound(_) => "EPSG:4979",
        _ => "EPSG:4326",
    }
}

pub(crate) fn dem_proj_grids(dem_crs: &iso19111::Crs) -> Result<BTreeSet<String>> {
    proj_grid_versions(wgs84_of_heights(dem_crs), &dem_crs.to_projjson())
        .map_err(|e| Error::Projection(e.to_string()))
}

fn transform_from_wgs84(
    dem_crs: &iso19111::Crs,
    scene_point: (f64, f64),
) -> Result<Option<projicio_core::Transform>> {
    if matches!(
        dem_crs,
        iso19111::Crs::Vertical(_) | iso19111::Crs::DerivedVertical(_)
    ) {
        return Err(Error::Crs(format!(
            "the DEM CRS {} has heights and no horizontal CRS, name both, such as EPSG:4326+3855",
            dem_crs.name()
        )));
    }
    let compound = matches!(dem_crs, iso19111::Crs::Compound(_));
    let projection_error = |e: projicio_core::Error| Error::Projection(e.to_string());
    if compound {
        let wgs84_3d = create_coordinate_reference_system(4979).map_err(projection_error)?;
        let candidates = crs_to_crs_operations(
            &wgs84_3d,
            dem_crs,
            None,
            None,
            CrsToCrsOptions::default(),
            GridAvailabilityUse::DiscardOperationIfMissingGrid,
        )
        .map_err(projection_error)?;
        // gdal runs a ballpark operation that leaves DEM heights unshifted when the geoid grid is missing
        if candidates
            .iter()
            .all(CandidateOperation::has_ballpark_transformation)
        {
            let geoid_grids: Vec<String> =
                operations_with_known_grids_available(&wgs84_3d, dem_crs, None)
                    .map_err(projection_error)?
                    .iter()
                    .filter(|candidate| !candidate.has_ballpark_transformation())
                    .flat_map(|candidate| {
                        candidate
                            .operation()
                            .grids_needed()
                            .into_iter()
                            .map(|grid| grid.file_name.to_string())
                            .collect::<Vec<_>>()
                    })
                    .collect();
            return Err(Error::Crs(format!(
                "the DEM CRS {} shifts heights to the ellipsoid through one of the grids {}, and none is in PROJ's search directories",
                dem_crs.name(),
                geoid_grids.join(", ")
            )));
        }
    }
    let transform =
        projicio_core::Transform::new(wgs84_of_heights(dem_crs), &dem_crs.to_projjson())
            .map_err(projection_error)?;
    if compound {
        return Ok(Some(transform));
    }
    // gdal's GDALRPCOpenDEM drops a transform that moves none of these points by 1e-12
    let points = [
        (-179.0, 89.0),
        (179.0, 89.0),
        (179.0, -89.0),
        (-179.0, -89.0),
        (0.0, 0.0),
        scene_point,
    ];
    let moves_none = points.iter().all(|&(x, y)| {
        transform
            .convert(Coord3d::new(x, y, 0.0))
            .is_ok_and(|moved| (moved.x - x).abs() < 1e-12 && (moved.y - y).abs() < 1e-12)
    });
    Ok((!moves_none).then_some(transform))
}

fn cubic_spline_kernel(value: f64) -> f64 {
    if value > 2.0 {
        return 0.0;
    }
    let cube_above_zero = |value: f64| match value <= 0.0 {
        true => 0.0,
        false => value * value * value,
    };
    let a = cube_above_zero(value + 2.0);
    let b = cube_above_zero(value + 1.0);
    let c = cube_above_zero(value);
    let d = cube_above_zero(value - 1.0);
    (1.0 / 6.0) * (a - (4.0 * b) + (6.0 * c) - (4.0 * d))
}

impl Dem {
    pub fn new(
        grid: DemGrid,
        crs: &iso19111::Crs,
        options: DemOptions,
        scene_point: (f64, f64),
    ) -> Result<Self> {
        let to_pixel_line = inverted_geotransform(&grid.geotransform).ok_or_else(|| {
            Error::Source(format!(
                "the DEM geotransform {:?} has no inverse",
                grid.geotransform
            ))
        })?;
        Ok(Dem {
            from_wgs84: transform_from_wgs84(crs, scene_point)?.map(Arc::new),
            metres_per_vertical_unit: metres_per_vertical_unit(crs),
            grid,
            options,
            to_pixel_line,
        })
    }

    pub(crate) fn at_level(&self, source_grid: &GridSpec, level: i8) -> Dem {
        let grid = self.grid.at_level(source_grid, level);
        Dem {
            to_pixel_line: inverted_geotransform(&grid.geotransform)
                .expect("ladder resolutions are above 0"),
            grid,
            options: self.options.clone(),
            from_wgs84: self.from_wgs84.clone(),
            metres_per_vertical_unit: self.metres_per_vertical_unit,
        }
    }

    pub(crate) fn dem_point(&self, longitude: f64, latitude: f64) -> Option<(f64, f64)> {
        match &self.from_wgs84 {
            None => Some((longitude, latitude)),
            Some(transform) => {
                converted(transform.as_ref(), Coord3d::new(longitude, latitude, 0.0))
            }
        }
    }

    pub(crate) fn lookup(
        &self,
        cells: &dyn DemCells,
        longitude: f64,
        latitude: f64,
    ) -> Result<HeightLookup> {
        let (mut x, y, shift) = match &self.from_wgs84 {
            None => (longitude, latitude, 0.0),
            Some(transform) => match transform.convert(Coord3d::new(longitude, latitude, 0.0)) {
                Ok(point) => (point.x, point.y, -point.z * self.metres_per_vertical_unit),
                // gdal's GDALRPCGetHeightAtLongLat fails here before it sets the DEM pixel and line, which stay 0
                Err(_) => {
                    return Ok(HeightLookup::Missed {
                        dem_pixel: 0.0,
                        dem_line: 0.0,
                    });
                }
            },
        };
        let mut retried = false;
        loop {
            let (pixel, line) = apply_geotransform(&self.to_pixel_line, x, y);
            if let Some(dem) = self.interpolated(cells, pixel, line)? {
                return Ok(HeightLookup::Found(self.height_at(shift, dem)));
            }
            let past_antimeridian = longitude >= 180.0 || longitude <= -180.0;
            let west = self.grid.geotransform[0];
            let east = west + self.grid.columns as f64 * self.grid.geotransform[1];
            let spans_world = (west - -180.0).abs() < 0.1 && (east - 180.0).abs() < 0.1;
            if !retried && self.from_wgs84.is_none() && past_antimeridian && spans_world {
                x = match longitude >= 180.0 {
                    true => longitude - 360.0,
                    false => longitude + 360.0,
                };
                retried = true;
                continue;
            }
            return Ok(match self.options.missing_value {
                Some(missing) => HeightLookup::Found(self.height_at(shift, missing)),
                None => HeightLookup::Missed {
                    dem_pixel: pixel,
                    dem_line: line,
                },
            });
        }
    }

    pub(crate) fn cell_windows(
        &self,
        longitude_latitudes: Vec<(f64, f64)>,
        margin_cells: f64,
    ) -> Vec<Bbox> {
        let windows: Vec<Bbox> = split_at_antimeridian(longitude_latitudes)
            .iter()
            .filter_map(|side| self.cell_window(side, margin_cells))
            .collect();
        match windows[..] {
            // utm coordinates have no jump at 180 degrees
            [west, east] if west.intersects(&east) => vec![west.union(&east)],
            _ => windows,
        }
    }

    fn cell_window(&self, longitude_latitudes: &[(f64, f64)], margin_cells: f64) -> Option<Bbox> {
        let mut covered: Option<Bbox> = None;
        for &(longitude, latitude) in longitude_latitudes {
            let Some((x, y)) = self.dem_point(longitude, latitude) else {
                continue;
            };
            let at = Bbox::new(x, y, x, y);
            covered = Some(covered.map_or(at, |covered| covered.union(&at)));
        }
        let covered = covered?;
        let [west, resolution, _, north, _, _] = self.grid.geotransform;
        let first_column = ((covered.min_x - west) / resolution - margin_cells).floor();
        let end_column = ((covered.max_x - west) / resolution + margin_cells).ceil();
        let first_row = ((north - covered.max_y) / resolution - margin_cells).floor();
        let end_row = ((north - covered.min_y) / resolution + margin_cells).ceil();
        Some(Bbox::new(
            west + first_column * resolution,
            north - end_row * resolution,
            west + end_column * resolution,
            north - first_row * resolution,
        ))
    }

    fn height_at(&self, shift: f64, dem: f64) -> f64 {
        shift + (self.options.height + dem * self.options.height_scale)
    }

    fn is_nodata(&self, value: f64) -> bool {
        // gdal compares cells with the band's nodata value, and DemWindow holds absent cells as NaN
        value.is_nan()
    }

    fn clamped_cell(&self, cells: &dyn DemCells, column: f64, row: f64) -> Result<f64> {
        // gdal's GDALInterpolateAtPoint repeats the edge cells for kernels that reach past the DEM
        let column = column.clamp(0.0, self.grid.columns as f64 - 1.0);
        let row = row.clamp(0.0, self.grid.rows as f64 - 1.0);
        cells.cell(column as usize, row as usize)
    }

    fn interpolated(
        &self,
        cells: &dyn DemCells,
        mut pixel: f64,
        mut line: f64,
    ) -> Result<Option<f64>> {
        let (columns, rows) = (self.grid.columns as f64, self.grid.rows as f64);
        let mut interpolation = self.options.interpolation;
        if interpolation == DemInterpolation::Near {
            // gdal's GDALInterpolateAtPoint moves points within 1e-5 past the right or bottom edge into the last cell
            if pixel >= columns && pixel <= columns + 1e-5 {
                pixel -= 0.25;
            }
            if line >= rows && line <= rows + 1e-5 {
                line -= 0.25;
            }
        }
        if !(0.0..=columns).contains(&pixel) || !(0.0..=rows).contains(&line) {
            return Ok(None);
        }
        if (columns < 4.0 || rows < 4.0) && interpolation == DemInterpolation::Cubic {
            interpolation = DemInterpolation::Bilinear;
        }
        if (columns < 2.0 || rows < 2.0) && interpolation == DemInterpolation::Bilinear {
            interpolation = DemInterpolation::Near;
        }
        match interpolation {
            DemInterpolation::Near => {
                let value = cells.cell(pixel as usize, line as usize)?;
                Ok((!self.is_nodata(value)).then_some(value))
            }
            DemInterpolation::Bilinear => {
                let around = self.bilinear_cells(cells, pixel, line)?;
                let touches_nodata = around.values.iter().any(|&value| self.is_nodata(value));
                Ok((!touches_nodata).then(|| around.interpolated()))
            }
            DemInterpolation::Cubic => self.cubic_spline(cells, pixel, line),
        }
    }

    fn bilinear_cells(&self, cells: &dyn DemCells, pixel: f64, line: f64) -> Result<BilinearCells> {
        let (x, y) = (pixel - 0.5, line - 0.5);
        let (column, row) = (x.floor(), y.floor());
        Ok(BilinearCells {
            values: [
                self.clamped_cell(cells, column, row)?,
                self.clamped_cell(cells, column + 1.0, row)?,
                self.clamped_cell(cells, column, row + 1.0)?,
                self.clamped_cell(cells, column + 1.0, row + 1.0)?,
            ],
            column_fraction: x - column,
            row_fraction: y - row,
        })
    }

    fn cubic_spline(&self, cells: &dyn DemCells, pixel: f64, line: f64) -> Result<Option<f64>> {
        let (x, y) = (pixel - 0.5, line - 0.5);
        let (column, row) = (x.floor(), y.floor());
        let (column_fraction, row_fraction) = (x - column, y - row);
        let mut weighted_sum = 0.0;
        let mut weight_sum = 0.0;
        for row_step in 0..4 {
            for column_step in 0..4 {
                let weight = cubic_spline_kernel(f64::from(column_step - 1) - column_fraction)
                    * cubic_spline_kernel(f64::from(row_step - 1) - row_fraction);
                let value = self.clamped_cell(
                    cells,
                    column + f64::from(column_step - 1),
                    row + f64::from(row_step - 1),
                )?;
                if self.is_nodata(value) {
                    continue;
                }
                weighted_sum += value * weight;
                weight_sum += weight;
            }
        }
        Ok((weight_sum != 0.0).then_some(weighted_sum / weight_sum))
    }

    pub(crate) fn edge_height(
        &self,
        cells: &dyn DemCells,
        mut pixel: f64,
        mut line: f64,
    ) -> Result<Option<f64>> {
        let (columns, rows) = (self.grid.columns as f64, self.grid.rows as f64);
        if pixel >= columns {
            pixel = columns - 0.5;
        } else if pixel < 0.0 {
            pixel = 0.5;
        }
        // gdal's RPCInverseTransformPoint tests the pixel again where it means the line, so lines above the DEM stay there
        if line >= rows {
            line = rows - 0.5;
        }
        self.interpolated(cells, pixel, line)
    }

    pub(crate) fn whole_line_fits(&self, points: &[(f64, f64)], latitude: f64) -> bool {
        let [_, x_per_longitude, x_per_latitude, _, y_per_longitude, _] = self.to_pixel_line;
        if self.from_wgs84.is_some()
            || x_per_longitude <= 0.0
            || x_per_latitude != 0.0
            || y_per_longitude != 0.0
        {
            return false;
        }
        let (mut west, mut east) = (points[0].0, points[0].0);
        for &(longitude, _) in &points[1..] {
            if longitude < west {
                west = longitude;
            }
            if longitude > east {
                east = longitude;
            }
        }
        let (west_pixel, line) = apply_geotransform(&self.to_pixel_line, west, latitude);
        let (east_pixel, _) = apply_geotransform(&self.to_pixel_line, east, latitude);
        // gdal's GDALRPCTransform reads near cells by their corners and the others by their centers
        let center = match self.options.interpolation {
            DemInterpolation::Near => 0.0,
            DemInterpolation::Bilinear | DemInterpolation::Cubic => 0.5,
        };
        let left = (west_pixel - center).floor();
        let right = (east_pixel - center).floor();
        let top = (line - center).floor();
        let (left, width, top, height) = match self.options.interpolation {
            DemInterpolation::Near => (left, right - left + 1.0, top, 1.0),
            DemInterpolation::Bilinear => (left, right - left + 2.0, top, 2.0),
            DemInterpolation::Cubic => (left - 1.0, right - left + 4.0, top - 1.0, 4.0),
        };
        left >= 0.0
            && left + width <= self.grid.columns as f64
            && top >= 0.0
            && top + height <= self.grid.rows as f64
    }

    pub(crate) fn whole_line_height(
        &self,
        cells: &dyn DemCells,
        longitude: f64,
        latitude: f64,
    ) -> Result<Option<f64>> {
        let (pixel, line) = apply_geotransform(&self.to_pixel_line, longitude, latitude);
        let dem = match self.options.interpolation {
            // gdal's GDALRPCTransformWholeLineWithDEM takes the first valid cell of four that touch nodata
            DemInterpolation::Bilinear => {
                let around = self.bilinear_cells(cells, pixel, line)?;
                match around.values.iter().any(|&value| self.is_nodata(value)) {
                    false => Some(around.interpolated()),
                    true => around
                        .values
                        .into_iter()
                        .find(|&value| !self.is_nodata(value)),
                }
            }
            DemInterpolation::Near | DemInterpolation::Cubic => {
                self.interpolated(cells, pixel, line)?
            }
        };
        // gdal's GDALRPCTransformWholeLineWithDEM scales the height option with the DEM height
        Ok(dem
            .or(self.options.missing_value)
            .map(|dem| (self.options.height + dem) * self.options.height_scale))
    }
}

pub enum SensorHeights<'a> {
    Constant(f64),
    Dem {
        dem: &'a Dem,
        cells: &'a (dyn DemCells + Sync),
    },
}

impl SensorHeights<'_> {
    pub(crate) fn height(&self, longitude: f64, latitude: f64) -> Result<Option<f64>> {
        match self {
            SensorHeights::Constant(height) => Ok(Some(*height)),
            SensorHeights::Dem { dem, cells } => {
                Ok(match dem.lookup(*cells, longitude, latitude)? {
                    HeightLookup::Found(height) => Some(height),
                    HeightLookup::Missed { .. } => None,
                })
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::caps::Crs;

    #[test]
    fn compound_dem_crs_without_its_geoid_grid_is_refused() {
        let crs = Crs::parse_projicio("EPSG:4326+5773").unwrap();
        let error = transform_from_wgs84(&crs, (12.5798, 41.8791))
            .err()
            .unwrap();
        assert!(error.to_string().contains("us_nga_egm96_15.tif"), "{error}");
    }

    #[test]
    fn a_utm_dem_is_read_across_180_degrees_in_one_window() {
        let dem = Dem::new(
            DemGrid {
                geotransform: [700_000.0, 30.0, 0.0, 5_300_000.0, 0.0, -30.0],
                columns: 4000,
                rows: 4000,
            },
            &Crs::parse_projicio("EPSG:32660").unwrap(),
            DemOptions {
                interpolation: DemInterpolation::Bilinear,
                missing_value: None,
                height: 0.0,
                height_scale: 1.0,
            },
            (180.0, 47.0),
        )
        .unwrap();
        let points = vec![(179.99, 47.0), (-179.99, 47.0), (-179.99, 47.01)];
        let windows = dem.cell_windows(points, 3.0);
        assert_eq!(windows.len(), 1, "{windows:?}");
        // 0.02 degrees of longitude are 1.52 km at 47 degrees north
        let width = windows[0].width();
        assert!((1_520.0..1_800.0).contains(&width), "{width}");
    }

    #[test]
    fn a_dem_crs_without_a_horizontal_part_is_refused() {
        for code in ["EPSG:3855", "EPSG:5773"] {
            let crs = Crs::parse_projicio(code).unwrap();
            let error = transform_from_wgs84(&crs, (12.5798, 41.8791))
                .err()
                .unwrap();
            assert!(error.to_string().contains("no horizontal CRS"), "{error}");
        }
    }

    #[test]
    fn the_geoid_under_heights_in_feet_is_added_in_metres() {
        projicio_core::horizontal_shift_grid::register_from_directory(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture"),
            "us_nga_egm08_25.tif",
        )
        .unwrap();
        // EPSG:4326+3855 with the height axis in feet
        const IN_FEET: &str = r#"COMPD_CS["a",GEOGCS["WGS 84",DATUM["WGS_1984",SPHEROID["WGS 84",6378137,298.257223563]],PRIMEM["Greenwich",0],UNIT["degree",0.0174532925199433]],VERT_CS["EGM2008 height (ft)",VERT_DATUM["EGM2008 geoid",2005,AUTHORITY["EPSG","1027"]],UNIT["foot",0.3048],AXIS["Up",UP]]]"#;
        let dem = Dem::new(
            DemGrid {
                geotransform: [12.0, 0.5, 0.0, 42.5, 0.0, -0.5],
                columns: 2,
                rows: 2,
            },
            &iso19111::Crs::from_wkt(IN_FEET).unwrap(),
            DemOptions {
                interpolation: DemInterpolation::Near,
                missing_value: None,
                height: 0.0,
                height_scale: 0.3048,
            },
            (12.5798, 41.8791),
        )
        .unwrap();
        let cells = DemWindow::new(0..2, 0..2, vec![1000.0; 4]).unwrap();
        let heights = SensorHeights::Dem {
            dem: &dem,
            cells: &cells,
        };
        let height = heights.height(12.5798, 41.8791).unwrap().unwrap();
        // 1000 feet and the 48.46287609 m of the test below
        assert!((height - (304.8 + 48.46287609)).abs() < 1e-6, "{height}");
    }

    #[test]
    fn heights_over_a_compound_dem_crs_match_cs2cs() {
        projicio_core::horizontal_shift_grid::register_from_directory(
            &std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/rpc_fixture"),
            "us_nga_egm08_25.tif",
        )
        .unwrap();
        let (longitude, latitude) = (12.5798, 41.8791);
        // cs2cs 9.8.1 of 41.8791 12.5798 0 from EPSG:4979 gives -48.46287609 for both, and 299179.23625411 4639185.25262083 in UTM
        let egm2008_height = 48.46287609;
        let (columns, rows) = (10, 10);
        // each cell is ten times its row plus its column
        let cells = DemWindow::new(0..columns, 0..rows, (0..100).map(f64::from).collect()).unwrap();
        for (crs, west, north, resolution, cell) in [
            ("EPSG:4326+3855", 12.0, 42.5, 0.1, 65.0),
            ("EPSG:32633+3855", 290_000.0, 4_645_000.0, 1_000.0, 59.0),
        ] {
            let dem = Dem::new(
                DemGrid {
                    geotransform: [west, resolution, 0.0, north, 0.0, -resolution],
                    columns,
                    rows,
                },
                &Crs::parse_projicio(crs).unwrap(),
                DemOptions {
                    interpolation: DemInterpolation::Near,
                    missing_value: None,
                    height: 0.0,
                    height_scale: 1.0,
                },
                (longitude, latitude),
            )
            .unwrap();
            let heights = SensorHeights::Dem {
                dem: &dem,
                cells: &cells,
            };
            let height = heights.height(longitude, latitude).unwrap().unwrap();
            assert!(
                (height - (cell + egm2008_height)).abs() < 1e-8,
                "{crs}: {height}"
            );
        }
    }
}
