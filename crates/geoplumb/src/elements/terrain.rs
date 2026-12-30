//! terrain derivatives over terrano kernels. both use a 3x3 neighborhood,
//! so the upstream plan widens the window by one cell of halo and compute
//! crops it back off, which is what keeps chunk borders seam-free

use crate::bands::RasterBands;
use crate::caps::{
    Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, SetField, ValueKind,
};
use crate::chunk::{CellsWithin, Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::error::{Error, Result};
use crate::window::{Bbox, DirtyArea, WindowReq};
use projicio_core::iso19111;
use terrano_core::{CellSpacing, Raster, SampleGrid, TypedBand};

pub(crate) const HALO_CELLS: f64 = 1.0;

pub(crate) fn single_band() -> CapsSet {
    CapsSet::one(CapsPattern::Raster(RasterPattern {
        bands: SetField::one(1),
        ..RasterPattern::default()
    }))
}

pub(crate) fn plan_with_halo(out: &WindowReq) -> WindowReq {
    out.with_window(out.bbox.expand(HALO_CELLS * out.resolution), out.resolution)
}

pub(crate) fn crop(result: TypedBand, input: &RasterChunk, out: &WindowReq) -> Result<Chunk> {
    let full = RasterChunk {
        bands: RasterBands::new(vec![result])?,
        bbox: input.bbox,
        resolution: input.resolution,
        crs: input.crs.clone(),
    };
    Ok(Chunk::Raster(full.crop_to(&out.bbox)))
}

pub struct Hillshade {
    pub azimuth: f64,
    pub altitude: f64,
    ground_metres: Option<GroundMetres>,
    data_bounds: Option<Bbox>,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GroundMetres {
    pub per_x_unit: f64,
    pub per_y_unit: f64,
}

impl Hillshade {
    pub fn new(azimuth: f64, altitude: f64) -> Self {
        Hillshade {
            azimuth,
            altitude,
            ground_metres: None,
            data_bounds: None,
        }
    }
}

impl GroundMetres {
    pub(crate) fn cell_spacing(&self, resolution: f64) -> CellSpacing {
        CellSpacing {
            x: resolution * self.per_x_unit,
            y: resolution * self.per_y_unit,
        }
    }

    pub fn of(crs: &Crs, extent: Option<Bbox>) -> Result<GroundMetres> {
        let definition = crs.projicio()?;
        let horizontal = match &definition {
            iso19111::Crs::Bound(bound) => &*bound.source_crs,
            other => other,
        };
        match horizontal {
            iso19111::Crs::Geographic(geographic) => {
                let extent = extent.ok_or_else(|| {
                Error::Crs(format!(
                    "terrain ops over {crs} need their input's extent for the latitude that scales degrees to metres"
                ))
            })?;
                let radians_per_unit = geographic.coordinate_system.axes[0].unit.conversion_to_si;
                // gdaldem scales degrees to metres once for the whole input, east-west at the latitude of its centre
                let per_y_unit = crs.metres_per_unit()?;
                let centre_latitude = (extent.min_y + extent.max_y) / 2.0 * radians_per_unit;
                Ok(GroundMetres {
                    per_x_unit: per_y_unit * centre_latitude.cos(),
                    per_y_unit,
                })
            }
            iso19111::Crs::Projected(_) => {
                let metres = crs.metres_per_unit()?;
                Ok(GroundMetres {
                    per_x_unit: metres,
                    per_y_unit: metres,
                })
            }
            _ => Err(Error::Crs(format!(
                "terrain ops need a geographic or projected crs, {crs} is neither"
            ))),
        }
    }
}

#[cfg(target_arch = "x86_64")]
fn divide_by_approximate_square_root(numerator: f32, value: f32) -> f32 {
    use std::arch::x86_64::{_mm_cvtss_f32, _mm_rsqrt_ss, _mm_set_ss};
    // gdaldem's GDALHillshadeAlg_same_res_multisample refines _mm_rsqrt_ps by one newton step, and an exact sqrt moves some cells by one grey level
    // sse is part of every x86_64 target, so these intrinsics are always available
    let estimate = unsafe { _mm_cvtss_f32(_mm_rsqrt_ss(_mm_set_ss(value))) };
    numerator * (estimate * (1.5 - value * 0.5 * (estimate * estimate)))
}

#[cfg(not(target_arch = "x86_64"))]
fn divide_by_approximate_square_root(numerator: f32, value: f32) -> f32 {
    numerator / value.sqrt()
}

pub trait ElevationCells {
    fn width(&self) -> usize;

    fn height(&self) -> usize;

    fn elevation(&self, column: usize, row: usize) -> Option<f64>;
}

impl ElevationCells for Raster {
    fn width(&self) -> usize {
        Raster::width(self)
    }

    fn height(&self) -> usize {
        Raster::height(self)
    }

    fn elevation(&self, column: usize, row: usize) -> Option<f64> {
        let value = self.data()[row * Raster::width(self) + column];
        (!self.is_nodata(value)).then_some(value)
    }
}

impl ElevationCells for CellsWithin<'_> {
    fn width(&self) -> usize {
        CellsWithin::width(self)
    }

    fn height(&self) -> usize {
        CellsWithin::height(self)
    }

    fn elevation(&self, column: usize, row: usize) -> Option<f64> {
        self.value(column, row)
    }
}

fn map_neighborhoods<T: Copy>(
    dem: &impl ElevationCells,
    outside: T,
    cell: impl Fn([f32; 9]) -> T,
) -> Vec<T> {
    let (width, height) = (dem.width(), dem.height());
    // gdaldem without -compute_edges writes nodata on the border and next to every nodata cell
    let mut values = vec![outside; width * height];
    if width < 3 || height < 3 {
        return values;
    }
    let read_row = |row: usize, elevations: &mut Vec<f32>| {
        elevations.clear();
        // gdal reads every non-integer dem into a float buffer
        elevations.extend((0..width).map(|column| {
            dem.elevation(column, row)
                .map_or(f32::NAN, |value| value as f32)
        }));
    };
    let mut rows = [Vec::new(), Vec::new(), Vec::new()];
    read_row(0, &mut rows[1]);
    read_row(1, &mut rows[2]);
    for row in 1..height - 1 {
        rows.rotate_left(1);
        read_row(row + 1, &mut rows[2]);
        let [above, middle, below] = &rows;
        for col in 1..width - 1 {
            let neighborhood = [
                above[col - 1],
                above[col],
                above[col + 1],
                middle[col - 1],
                middle[col],
                middle[col + 1],
                below[col - 1],
                below[col],
                below[col + 1],
            ];
            if neighborhood.iter().any(|v| v.is_nan()) {
                continue;
            }
            values[row * width + col] = cell(neighborhood);
        }
    }
    values
}

pub fn gdaldem_hillshade(
    dem: &impl ElevationCells,
    ground: GroundMetres,
    resolution: f64,
    azimuth: f64,
    altitude: f64,
) -> Vec<u8> {
    // gdaldem's GDALCreateHillshadeData and hillshade kernels in float, with a z factor of 1
    let inverse_x_metres = (1.0 / (resolution * ground.per_x_unit)) as f32;
    let inverse_y_metres = (1.0 / (-resolution * ground.per_y_unit)) as f32;
    let degrees_to_radians = (std::f64::consts::PI / 180.0) as f32;
    let altitude = altitude as f32 * degrees_to_radians;
    let azimuth = azimuth as f32 * degrees_to_radians;
    let z_factor = 1.0f32 / 8.0;
    let cos_altitude_z = altitude.cos() * z_factor;
    let sin_altitude_254 = 254.0 * altitude.sin();
    let cos_azimuth_254 = 254.0 * (azimuth.cos() * cos_altitude_z);
    let sin_azimuth_254 = 254.0 * (azimuth.sin() * cos_altitude_z);
    let square_z = z_factor * z_factor;
    // gdaldem runs GDALHillshadeAlg_same_res_multisample when pixels are square and both scales agree
    let same_scale = ground.per_x_unit == ground.per_y_unit;
    let sin_azimuth_254_inverse = sin_azimuth_254 * inverse_x_metres;
    let cos_azimuth_254_inverse = cos_azimuth_254 * -inverse_x_metres;
    let square_z_inverse = square_z * inverse_x_metres * inverse_x_metres;
    map_neighborhoods(dem, 0u8, |w| {
        let cang = if same_scale {
            let three_minus_five = w[3] - w[5];
            let one_minus_seven = w[1] - w[7];
            let six_minus_two = w[6] - w[2];
            let x = w[0] - w[8] + three_minus_five + three_minus_five + six_minus_two;
            let y = w[0] - w[8] + one_minus_seven + one_minus_seven - six_minus_two;
            let numerator =
                sin_altitude_254 + sin_azimuth_254_inverse * x + cos_azimuth_254_inverse * y;
            let denominator = 1.0 + square_z_inverse * (x * x + y * y);
            (divide_by_approximate_square_root(numerator, denominator) + 1.0).max(1.0)
        } else {
            let x = ((w[0] + w[3] + w[3] + w[6]) - (w[2] + w[5] + w[5] + w[8])) * inverse_x_metres;
            let y = ((w[6] + w[7] + w[7] + w[8]) - (w[0] + w[1] + w[1] + w[2])) * inverse_y_metres;
            let cang_254 = (sin_altitude_254 - (y * cos_azimuth_254 - x * sin_azimuth_254))
                / (1.0 + square_z * (x * x + y * y)).sqrt();
            if cang_254 <= 0.0 { 1.0 } else { 1.0 + cang_254 }
        };
        // gdal's GDALCopyWord from float to byte adds a half and clamps before truncating
        (cang + 0.5).clamp(0.0, 255.0) as u8
    })
}

impl Transform for Hillshade {
    fn identity(&self) -> String {
        format!(
            "Hillshade u8 azimuth={:?} altitude={:?}",
            self.azimuth, self.altitude
        )
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(
            single_band(),
            ValueKind::Continuous,
            Dtype::U8 { nodata: Some(0) },
        )
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let Caps::Raster(raster) = input else {
            return Err(Error::Kind("raster"));
        };
        self.ground_metres = Some(GroundMetres::of(&raster.crs, area.extent)?);
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let ground = self
            .ground_metres
            .expect("the engine configures every transform before it computes");
        let dem = input.cells_within(0, self.data_bounds)?;
        let shade = gdaldem_hillshade(&dem, ground, input.resolution, self.azimuth, self.altitude);
        let samples = SampleGrid::new(dem.width(), dem.height(), input.resolution, shade)?;
        crop(
            TypedBand::U8 {
                samples,
                nodata: Some(0),
            },
            input,
            out,
        )
    }
}

fn gdaldem_window(dem: &Raster, row: usize, col: usize) -> Option<[f32; 9]> {
    let width = dem.width();
    let at = |r: usize, c: usize| dem.data()[r * width + c];
    let window = [
        at(row - 1, col - 1),
        at(row - 1, col),
        at(row - 1, col + 1),
        at(row, col - 1),
        at(row, col),
        at(row, col + 1),
        at(row + 1, col - 1),
        at(row + 1, col),
        at(row + 1, col + 1),
    ];
    if window.iter().any(|v| v.is_nan() || *v == dem.nodata) {
        return None;
    }
    // gdal reads every non-integer dem into a float buffer
    Some(window.map(|v| v as f32))
}

const RADIANS_TO_DEGREES: f32 = (180.0 / std::f64::consts::PI) as f32;

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum SlopeUnit {
    #[default]
    Degrees,
    Percent,
}

fn gdaldem_slope(dem: &Raster, ground: GroundMetres, resolution: f64, unit: SlopeUnit) -> Raster {
    // gdaldem's GDALCreateSlopeData and GDALSlopeHornAlg in float
    let inverse_x_metres = 1.0f32 / (resolution * ground.per_x_unit) as f32;
    let inverse_y_metres = 1.0f32 / (-resolution * ground.per_y_unit) as f32;
    let mut slope = Raster::new(dem.width(), dem.height(), dem.cell_size, dem.nodata);
    for row in 1..dem.height().saturating_sub(1) {
        for col in 1..dem.width().saturating_sub(1) {
            let Some(w) = gdaldem_window(dem, row, col) else {
                continue;
            };
            let x = ((w[0] + w[3] + w[3] + w[6]) - (w[2] + w[5] + w[5] + w[8])) * inverse_x_metres;
            let y = ((w[6] + w[7] + w[7] + w[8]) - (w[0] + w[1] + w[1] + w[2])) * inverse_y_metres;
            let rise_over_run = (x * x + y * y).sqrt() * (1.0 / 8.0);
            let steepness = match unit {
                SlopeUnit::Degrees => rise_over_run.atan() * RADIANS_TO_DEGREES,
                SlopeUnit::Percent => 100.0 * rise_over_run,
            };
            slope.set(row, col, f64::from(steepness));
        }
    }
    slope
}

#[derive(Default)]
pub struct Slope {
    unit: SlopeUnit,
    ground_metres: Option<GroundMetres>,
    data_bounds: Option<Bbox>,
}

impl Slope {
    pub fn new(unit: SlopeUnit) -> Slope {
        Slope {
            unit,
            ..Slope::default()
        }
    }
}

impl Transform for Slope {
    fn identity(&self) -> String {
        format!("Slope unit={:?}", self.unit)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(single_band(), ValueKind::Continuous, Dtype::F64)
    }

    fn configure(&mut self, input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        let Caps::Raster(raster) = input else {
            return Err(Error::Kind("raster"));
        };
        self.ground_metres = Some(GroundMetres::of(&raster.crs, area.extent)?);
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let ground = self
            .ground_metres
            .expect("the engine configures every transform before it computes");
        let sloped = gdaldem_slope(
            &*input.band_within(0, self.data_bounds)?,
            ground,
            input.resolution,
            self.unit,
        );
        crop(TypedBand::F64(sloped), input, out)
    }
}

pub fn gdaldem_aspect(dem: &Raster) -> Raster {
    // gdaldem's GDALAspectAlg in float, as an azimuth with flat cells as nodata
    let mut aspect = Raster::new(dem.width(), dem.height(), dem.cell_size, dem.nodata);
    for row in 1..dem.height().saturating_sub(1) {
        for col in 1..dem.width().saturating_sub(1) {
            let Some(w) = gdaldem_window(dem, row, col) else {
                continue;
            };
            let x = (w[2] + w[5] + w[5] + w[8]) - (w[0] + w[3] + w[3] + w[6]);
            let y = (w[6] + w[7] + w[7] + w[8]) - (w[0] + w[1] + w[1] + w[2]);
            if x == 0.0 && y == 0.0 {
                continue;
            }
            let angle = y.atan2(-x) * RADIANS_TO_DEGREES;
            let azimuth = if angle > 90.0 {
                450.0 - angle
            } else {
                90.0 - angle
            };
            let azimuth = if azimuth == 360.0 { 0.0 } else { azimuth };
            aspect.set(row, col, f64::from(azimuth));
        }
    }
    aspect
}

/// downslope direction in degrees. a flat cell has no direction, so it
/// comes out nodata rather than pointing north
#[derive(Default)]
pub struct Aspect {
    data_bounds: Option<Bbox>,
}

impl Transform for Aspect {
    fn identity(&self) -> String {
        "Aspect".into()
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(single_band(), ValueKind::Continuous, Dtype::F64)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let faced = gdaldem_aspect(&*input.band_within(0, self.data_bounds)?);
        crop(TypedBand::F64(faced), input, out)
    }
}

#[derive(
    Debug,
    Clone,
    Copy,
    Default,
    PartialEq,
    Eq,
    serde::Serialize,
    serde::Deserialize,
    schemars::JsonSchema,
)]
#[serde(rename_all = "lowercase")]
pub enum RuggednessAlgorithm {
    #[default]
    Riley,
    Wilson,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerrainIndex {
    Ruggedness(RuggednessAlgorithm),
    TopographicPosition,
    Roughness,
}

impl TerrainIndex {
    fn of(self, cells: [f32; 9]) -> f32 {
        let centre = cells[4];
        let neighbours = [0, 1, 2, 3, 5, 6, 7, 8].map(|index| cells[index]);
        match self {
            // gdaldem's GDALTRIAlgRiley subtracts in float and sums the squares in double
            TerrainIndex::Ruggedness(RuggednessAlgorithm::Riley) => neighbours
                .iter()
                .map(|value| {
                    let difference = f64::from(value - centre);
                    difference * difference
                })
                .sum::<f64>()
                .sqrt() as f32,
            // gdaldem's GDALTRIAlgWilson
            TerrainIndex::Ruggedness(RuggednessAlgorithm::Wilson) => {
                neighbours
                    .iter()
                    .map(|value| (value - centre).abs())
                    .sum::<f32>()
                    * 0.125
            }
            // gdaldem's GDALTPIAlg
            TerrainIndex::TopographicPosition => centre - neighbours.iter().sum::<f32>() * 0.125,
            // gdaldem's GDALRoughnessAlg
            TerrainIndex::Roughness => {
                let highest = cells.iter().copied().fold(f32::NEG_INFINITY, f32::max);
                let lowest = cells.iter().copied().fold(f32::INFINITY, f32::min);
                highest - lowest
            }
        }
    }
}

pub struct TerrainIndexBand {
    index: TerrainIndex,
    data_bounds: Option<Bbox>,
}

impl TerrainIndexBand {
    pub fn new(index: TerrainIndex) -> TerrainIndexBand {
        TerrainIndexBand {
            index,
            data_bounds: None,
        }
    }
}

impl Transform for TerrainIndexBand {
    fn identity(&self) -> String {
        format!("TerrainIndex {:?}", self.index)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(single_band(), ValueKind::Continuous, Dtype::F32)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        Ok(())
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(plan_with_halo(out))
    }

    fn spread(&self, dirty: &Bbox, resolution: f64) -> DirtyArea {
        DirtyArea::Bbox(dirty.expand(HALO_CELLS * resolution))
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?;
        let dem = input.cells_within(0, self.data_bounds)?;
        let values = map_neighborhoods(&dem, f32::NAN, |cells| self.index.of(cells));
        let samples = SampleGrid::new(dem.width(), dem.height(), input.resolution, values)?;
        crop(TypedBand::F32(samples), input, out)
    }
}
