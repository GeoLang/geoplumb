use crate::bands::{RasterBands, narrowed};
use crate::caps::{Caps, Constraint, Dtype, ValueKind};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::Transform;
use crate::elements::sieve::{check_integer_band, region_within_input_extent};
use crate::elements::terrain::single_band;
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::Raster;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DistanceUnits {
    Pixels,
    Georeferenced,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ProximityOptions {
    pub target_values: Vec<f64>,
    pub distance_units: DistanceUnits,
    pub maximum_distance: Option<f64>,
    pub nodata: f64,
    pub use_input_nodata: bool,
    pub fixed_buffer_value: Option<f64>,
}

struct ProximitySweep {
    targets: Vec<bool>,
    measured: Vec<bool>,
    width: usize,
    maximum_distance: f64,
}

fn squared_distance(target: (usize, usize), column: usize, row: usize) -> f64 {
    let column_offset = target.0 as f64 - column as f64;
    let row_offset = target.1 as f64 - row as f64;
    column_offset * column_offset + row_offset * row_offset
}

impl ProximitySweep {
    fn sweep_line(
        &self,
        row: usize,
        columns: &[usize],
        nearest: &mut [Option<(usize, usize)>],
        line: &mut [f32],
    ) {
        let reach = self.maximum_distance.max(self.width as f64);
        // GDAL's ProcessProximityLine: a cell's nearest target is the closest of its own, the previous cell's and the next cell's, whose entry is still from the row before
        for (position, &column) in columns.iter().enumerate() {
            let index = row * self.width + column;
            if self.targets[index] {
                line[column] = 0.0;
                nearest[column] = Some((column, row));
                continue;
            }
            let mut nearest_squared = reach * reach * 2.0;
            if let Some(target) = nearest[column] {
                let squared = squared_distance(target, column, row);
                if squared < nearest_squared {
                    nearest_squared = squared;
                } else {
                    nearest[column] = None;
                }
            }
            let before = position.checked_sub(1).map(|before| columns[before]);
            let after = columns.get(position + 1).copied();
            for neighbour in [before, after].into_iter().flatten() {
                let Some(target) = nearest[neighbour] else {
                    continue;
                };
                let squared = squared_distance(target, column, row);
                if squared < nearest_squared {
                    nearest_squared = squared;
                    nearest[column] = Some(target);
                }
            }
            let nearer = line[column] < 0.0
                || nearest_squared < f64::from(line[column]) * f64::from(line[column]);
            let reached = nearest_squared <= self.maximum_distance * self.maximum_distance;
            if nearest[column].is_some() && self.measured[index] && reached && nearer {
                line[column] = nearest_squared.sqrt() as f32;
            }
        }
    }
}

fn gdal_proximity(
    raster: &Raster,
    stored_nodata: Option<f64>,
    options: &ProximityOptions,
    resolution: f64,
) -> Vec<f64> {
    let (width, height) = (raster.width(), raster.height());
    let distance_scale = match options.distance_units {
        DistanceUnits::Pixels => 1.0,
        DistanceUnits::Georeferenced => resolution,
    };
    // GDALComputeProximity searches width plus height pixels without a maximum distance
    let maximum_distance = options
        .maximum_distance
        .map_or((width + height) as f64, |distance| {
            distance / distance_scale
        });
    let data = raster.data();
    let sweep = ProximitySweep {
        targets: data
            .iter()
            .map(|&value| {
                // GDALComputeProximity tests the stored value, so a nodata cell is a target like any other
                let stored = match stored_nodata {
                    Some(nodata) if value.is_nan() => nodata,
                    _ => value,
                };
                // GDALComputeProximity measures from every nonzero cell when no target values are given
                if options.target_values.is_empty() {
                    stored != 0.0
                } else {
                    options.target_values.contains(&stored)
                }
            })
            .collect(),
        measured: data
            .iter()
            .map(|&value| !(options.use_input_nodata && raster.is_nodata(value)))
            .collect(),
        width,
        maximum_distance,
    };
    let forward: Vec<usize> = (0..width).collect();
    let backward: Vec<usize> = (0..width).rev().collect();
    let mut proximity = vec![-1.0f32; width * height];
    let mut nearest: Vec<Option<(usize, usize)>> = vec![None; width];
    for row in 0..height {
        let line = &mut proximity[row * width..(row + 1) * width];
        sweep.sweep_line(row, &forward, &mut nearest, line);
        sweep.sweep_line(row, &backward, &mut nearest, line);
    }
    nearest.fill(None);
    for row in (0..height).rev() {
        let line = &mut proximity[row * width..(row + 1) * width];
        sweep.sweep_line(row, &backward, &mut nearest, line);
        sweep.sweep_line(row, &forward, &mut nearest, line);
    }
    proximity
        .into_iter()
        .map(|distance| {
            let cell = if distance < 0.0 {
                options.nodata as f32
            } else if distance > 0.0 {
                options
                    .fixed_buffer_value
                    .map_or(distance * distance_scale as f32, |value| value as f32)
            } else {
                distance
            };
            f64::from(cell)
        })
        .collect()
}

pub struct Proximity {
    pub options: ProximityOptions,
    region: Option<Bbox>,
}

impl Proximity {
    pub fn new(options: ProximityOptions, region: Option<Bbox>) -> Proximity {
        Proximity { options, region }
    }
}

impl Transform for Proximity {
    fn identity(&self) -> String {
        format!("Proximity {:?} region={:?}", self.options, self.region)
    }

    fn constraint(&self) -> Constraint {
        Constraint::pinned_value_kind_and_dtype(single_band(), ValueKind::Continuous, Dtype::F32)
    }

    fn configure(
        &mut self,
        input: &Caps,
        input_extent: Option<Bbox>,
        _output: &Caps,
    ) -> Result<()> {
        check_integer_band("proximity", input)?;
        if let Some(distance) = self.options.maximum_distance
            && !(distance.is_finite() && distance > 0.0)
        {
            return Err(Error::InvalidGraph(format!(
                "proximity needs a positive maximum distance, got {distance}"
            )));
        }
        self.region = Some(region_within_input_extent(
            "proximity",
            self.region,
            input_extent,
        )?);
        Ok(())
    }

    fn region(&self) -> Option<Bbox> {
        self.region
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let input = input.raster()?.crop_to(&out.bbox);
        let band = input
            .bands
            .band(0)
            .ok_or(Error::Source("empty input chunk".into()))?;
        let distances = gdal_proximity(
            &band.to_raster(),
            band.integer_nodata(),
            &self.options,
            input.resolution,
        );
        let distances = narrowed(
            Dtype::F32,
            input.width(),
            input.height(),
            input.resolution,
            distances,
        );
        Ok(Chunk::Raster(RasterChunk {
            bands: RasterBands::new(vec![distances])?,
            bbox: input.bbox,
            resolution: input.resolution,
            crs: input.crs.clone(),
        }))
    }
}
