use std::sync::Arc;

use projicio_core::Coord3d;

use crate::elements::sensor_heights::SensorHeights;
use crate::elements::sensor_ortho::{LevelRatio, SensorGeometry, SensorModel};
use crate::error::{Error, Result};

type Vector = [f64; 3];

fn difference(a: Vector, b: Vector) -> Vector {
    [a[0] - b[0], a[1] - b[1], a[2] - b[2]]
}

fn dot(a: Vector, b: Vector) -> f64 {
    a[0] * b[0] + a[1] * b[1] + a[2] * b[2]
}

fn cross(a: Vector, b: Vector) -> Vector {
    [
        a[1] * b[2] - a[2] * b[1],
        a[2] * b[0] - a[0] * b[2],
        a[0] * b[1] - a[1] * b[0],
    ]
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct StateVector {
    pub(crate) seconds: f64,
    pub(crate) position: Vector,
    pub(crate) velocity: Vector,
}

const NODES_PER_SEGMENT: usize = 4;
const COEFFICIENTS: usize = 2 * NODES_PER_SEGMENT;

#[derive(Debug, Clone)]
struct OrbitSegment {
    start: f64,
    duration: f64,
    scaled_time_polynomials: [[f64; COEFFICIENTS]; 3],
}

#[derive(Debug, Clone, Copy)]
struct OrbitState {
    position: Vector,
    velocity: Vector,
    acceleration: Vector,
}

fn hermite_coefficients(nodes: &[(f64, f64, f64)]) -> [f64; COEFFICIENTS] {
    let count = 2 * nodes.len();
    let at = |index: usize| nodes[index / 2];
    let mut differences: Vec<f64> = (0..count).map(|index| at(index).1).collect();
    let mut coefficients = [0.0; COEFFICIENTS];
    let mut basis = [0.0; COEFFICIENTS];
    basis[0] = 1.0;
    coefficients[0] = differences[0];
    for order in 1..count {
        for index in 0..count - order {
            let span = at(index + order).0 - at(index).0;
            differences[index] = match span == 0.0 {
                true => at(index).2,
                false => (differences[index + 1] - differences[index]) / span,
            };
        }
        let root = at(order - 1).0;
        for power in (0..COEFFICIENTS).rev() {
            let lower = if power == 0 { 0.0 } else { basis[power - 1] };
            basis[power] = lower - root * basis[power];
        }
        for (coefficient, basis) in coefficients.iter_mut().zip(basis) {
            *coefficient += differences[0] * basis;
        }
    }
    coefficients
}

impl OrbitSegment {
    fn state(&self, seconds: f64) -> OrbitState {
        let x = (seconds - self.start) / self.duration;
        let mut state = OrbitState {
            position: [0.0; 3],
            velocity: [0.0; 3],
            acceleration: [0.0; 3],
        };
        for (axis, coefficients) in self.scaled_time_polynomials.iter().enumerate() {
            let (mut value, mut slope, mut half_curvature) = (0.0, 0.0, 0.0);
            for &coefficient in coefficients.iter().rev() {
                half_curvature = half_curvature * x + slope;
                slope = slope * x + value;
                value = value * x + coefficient;
            }
            state.position[axis] = value;
            state.velocity[axis] = slope / self.duration;
            state.acceleration[axis] = 2.0 * half_curvature / (self.duration * self.duration);
        }
        state
    }
}

#[derive(Debug, Clone)]
struct Orbit {
    segments: Vec<OrbitSegment>,
    end: f64,
}

impl Orbit {
    fn new(vectors: &[StateVector]) -> std::result::Result<Orbit, String> {
        if vectors.len() < NODES_PER_SEGMENT {
            return Err(format!(
                "has {} orbit state vectors, and the orbit needs {NODES_PER_SEGMENT}",
                vectors.len()
            ));
        }
        if vectors
            .windows(2)
            .any(|pair| pair[1].seconds <= pair[0].seconds)
        {
            return Err("has orbit state vectors that are not in time order".to_string());
        }
        let segments = (0..vectors.len() - 1)
            .map(|index| {
                let first = index
                    .saturating_sub(1)
                    .min(vectors.len() - NODES_PER_SEGMENT);
                let start = vectors[index].seconds;
                let duration = vectors[index + 1].seconds - start;
                let scaled_time_polynomials = std::array::from_fn(|axis| {
                    let nodes: Vec<(f64, f64, f64)> = vectors[first..first + NODES_PER_SEGMENT]
                        .iter()
                        .map(|vector| {
                            (
                                (vector.seconds - start) / duration,
                                vector.position[axis],
                                vector.velocity[axis] * duration,
                            )
                        })
                        .collect();
                    hermite_coefficients(&nodes)
                });
                OrbitSegment {
                    start,
                    duration,
                    scaled_time_polynomials,
                }
            })
            .collect();
        Ok(Orbit {
            segments,
            end: vectors[vectors.len() - 1].seconds,
        })
    }

    fn state(&self, seconds: f64) -> OrbitState {
        let after = self
            .segments
            .partition_point(|segment| segment.start <= seconds);
        self.segments[after.saturating_sub(1)].state(seconds)
    }

    fn zero_doppler(&self, point: Vector, start: f64) -> Option<ZeroDoppler> {
        // seven micrometres along the orbit
        const TIME_TOLERANCE: f64 = 1e-9;
        const ITERATIONS: usize = 20;
        let first = self.segments[0].start;
        let mut seconds = start;
        for _ in 0..ITERATIONS {
            let state = self.state(seconds);
            let sight = difference(point, state.position);
            let slope = dot(sight, state.acceleration) - dot(state.velocity, state.velocity);
            let step = -dot(sight, state.velocity) / slope;
            seconds += step;
            if step.abs() < TIME_TOLERANCE {
                // sentinel-1 looks to the right of its track
                let right = cross(state.velocity, state.position);
                return (dot(sight, right) > 0.0).then_some(ZeroDoppler {
                    seconds,
                    slant_range: dot(sight, sight).sqrt(),
                });
            }
            if !(first..=self.end).contains(&seconds) {
                return None;
            }
        }
        None
    }
}

#[derive(Debug, Clone, Copy)]
struct ZeroDoppler {
    seconds: f64,
    slant_range: f64,
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GroundRangeRecord {
    pub(crate) seconds: f64,
    pub(crate) slant_range_origin: f64,
    pub(crate) ground_range_origin: f64,
    pub(crate) coefficients: Vec<f64>,
}

#[derive(Debug, Clone, Copy)]
struct GroundRange {
    metres: f64,
    per_slant_metre: f64,
}

impl GroundRangeRecord {
    fn ground_range(&self, slant_range: f64) -> GroundRange {
        let x = slant_range - self.slant_range_origin;
        let (mut metres, mut per_slant_metre) = (0.0, 0.0);
        for &coefficient in self.coefficients.iter().rev() {
            per_slant_metre = per_slant_metre * x + metres;
            metres = metres * x + coefficient;
        }
        GroundRange {
            metres: metres - self.ground_range_origin,
            per_slant_metre,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub(crate) struct GridPoint {
    pub(crate) seconds: f64,
    pub(crate) slant_range: f64,
    pub(crate) line: f64,
    pub(crate) pixel: f64,
    pub(crate) longitude: f64,
    pub(crate) latitude: f64,
    pub(crate) height: f64,
}

#[derive(Debug, PartialEq)]
pub(crate) struct RangeDopplerAnnotation {
    pub(crate) state_vectors: Vec<StateVector>,
    pub(crate) ground_range_records: Vec<GroundRangeRecord>,
    pub(crate) grid: Vec<GridPoint>,
    pub(crate) line_interval: f64,
    pub(crate) pixel_spacing: f64,
}

fn nearest_point(grid: &[GridPoint], line: f64, pixel: f64) -> &GridPoint {
    let distance = |point: &GridPoint| (point.line - line).hypot(point.pixel - pixel);
    grid.iter()
        .min_by(|a, b| distance(a).total_cmp(&distance(b)))
        .expect("RangeDopplerGeometry::new refuses an empty grid")
}

pub(crate) struct RangeDopplerGeometry {
    annotation: RangeDopplerAnnotation,
    identity: String,
    orbit: Orbit,
    nearest_slant_range: f64,
    farthest_slant_range: f64,
    to_geocentric: projicio_core::Transform,
    to_geodetic: projicio_core::Transform,
}

impl RangeDopplerGeometry {
    pub(crate) fn new(
        annotation: RangeDopplerAnnotation,
        identity: String,
    ) -> std::result::Result<RangeDopplerGeometry, String> {
        if annotation.grid.is_empty() {
            return Err("has an empty geolocation grid".to_string());
        }
        let records = &annotation.ground_range_records;
        if records.is_empty() {
            return Err("has no slant range to ground range coefficients".to_string());
        }
        if records
            .windows(2)
            .any(|pair| pair[1].seconds <= pair[0].seconds)
        {
            return Err("has coordinate conversions that are not in time order".to_string());
        }
        let slant_ranges = annotation.grid.iter().map(|point| point.slant_range);
        let transform = |from: &str, to: &str| {
            projicio_core::Transform::new(from, to).map_err(|e| e.to_string())
        };
        Ok(RangeDopplerGeometry {
            orbit: Orbit::new(&annotation.state_vectors)?,
            nearest_slant_range: slant_ranges.clone().fold(f64::INFINITY, f64::min),
            farthest_slant_range: slant_ranges.fold(f64::NEG_INFINITY, f64::max),
            to_geocentric: transform("EPSG:4979", "EPSG:4978")?,
            to_geodetic: transform("EPSG:4978", "EPSG:4979")?,
            annotation,
            identity,
        })
    }

    fn geocentric(&self, longitude: f64, latitude: f64, height: f64) -> Result<Vector> {
        self.to_geocentric
            .convert(Coord3d::new(longitude, latitude, height))
            .map(|point| [point.x, point.y, point.z])
            .map_err(|e| Error::Projection(e.to_string()))
    }

    fn geodetic(&self, point: Vector) -> Result<Coord3d> {
        self.to_geodetic
            .convert(Coord3d::new(point[0], point[1], point[2]))
            .map_err(|e| Error::Projection(e.to_string()))
    }

    fn ground_range(&self, seconds: f64, slant_range: f64) -> GroundRange {
        // the polynomials are fitted between these ranges and turn back outside them
        let fitted = slant_range.clamp(self.nearest_slant_range, self.farthest_slant_range);
        let records = &self.annotation.ground_range_records;
        let after = records.partition_point(|record| record.seconds <= seconds);
        let next = after.min(records.len() - 1);
        let previous = after.saturating_sub(1);
        let before = records[previous].ground_range(fitted);
        let ground = match next == previous {
            true => before,
            false => {
                let span = records[next].seconds - records[previous].seconds;
                let weight = (seconds - records[previous].seconds) / span;
                let after = records[next].ground_range(fitted);
                GroundRange {
                    metres: before.metres + (after.metres - before.metres) * weight,
                    per_slant_metre: before.per_slant_metre
                        + (after.per_slant_metre - before.per_slant_metre) * weight,
                }
            }
        };
        GroundRange {
            metres: ground.metres + (slant_range - fitted) * ground.per_slant_metre,
            ..ground
        }
    }

    fn slant_range(&self, seconds: f64, ground_range: f64, start: f64) -> Option<f64> {
        const ITERATIONS: usize = 20;
        let mut slant_range = start;
        for _ in 0..ITERATIONS {
            let ground = self.ground_range(seconds, slant_range);
            let step = (ground_range - ground.metres) / ground.per_slant_metre;
            slant_range += step;
            if step.abs() < 1e-6 {
                return Some(slant_range);
            }
        }
        None
    }

    fn point_at_height(
        &self,
        sensor: &OrbitState,
        slant_range: f64,
        height: f64,
        start: Vector,
    ) -> Result<Option<(Vector, Coord3d)>> {
        const ITERATIONS: usize = 20;
        let mut point = start;
        for _ in 0..ITERATIONS {
            let geodetic = self.geodetic(point)?;
            let (sin_longitude, cos_longitude) = geodetic.x.to_radians().sin_cos();
            let (sin_latitude, cos_latitude) = geodetic.y.to_radians().sin_cos();
            let up = [
                cos_latitude * cos_longitude,
                cos_latitude * sin_longitude,
                sin_latitude,
            ];
            let sight = difference(point, sensor.position);
            let distance = dot(sight, sight).sqrt();
            let toward = sight.map(|part| part / distance);
            let speed = dot(sensor.velocity, sensor.velocity).sqrt();
            let along = sensor.velocity.map(|part| part / speed);
            let missing = [
                -dot(sight, along),
                slant_range - distance,
                height - geodetic.z,
            ];
            if missing.iter().all(|metres| metres.abs() < 1e-5) {
                return Ok(Some((point, geodetic)));
            }
            let volume = dot(along, cross(toward, up));
            let steps = [cross(toward, up), cross(up, along), cross(along, toward)];
            for (axis, coordinate) in point.iter_mut().enumerate() {
                *coordinate += (0..3)
                    .map(|row| missing[row] * steps[row][axis])
                    .sum::<f64>()
                    / volume;
            }
        }
        Ok(None)
    }

    fn ground_point(
        &self,
        pixel: f64,
        line: f64,
        heights: &SensorHeights,
    ) -> Result<Option<(f64, f64)>> {
        // annotated coordinates are at pixel centers
        let line = line - 0.5;
        let pixel = pixel - 0.5;
        let nearest = nearest_point(&self.annotation.grid, line, pixel);
        let seconds = line * self.annotation.line_interval;
        let ground_range = pixel * self.annotation.pixel_spacing;
        let Some(slant_range) = self.slant_range(seconds, ground_range, nearest.slant_range) else {
            return Ok(None);
        };
        let sensor = self.orbit.state(seconds);
        let mut point = self.geocentric(nearest.longitude, nearest.latitude, nearest.height)?;
        let mut height = nearest.height;
        let (mut below, mut above) = (f64::NEG_INFINITY, f64::INFINITY);
        let mut last: Option<(f64, f64)> = None;
        const ITERATIONS: usize = 100;
        const HEIGHT_TOLERANCE: f64 = 1e-4;
        for iteration in 0..ITERATIONS {
            let Some((found, geodetic)) =
                self.point_at_height(&sensor, slant_range, height, point)?
            else {
                return Ok(None);
            };
            point = found;
            let Some(ground) = heights.height(geodetic.x, geodetic.y)? else {
                return Ok(None);
            };
            let rise = ground - height;
            if rise.abs() < HEIGHT_TOLERANCE || above - below < HEIGHT_TOLERANCE {
                return Ok(Some((geodetic.x, geodetic.y)));
            }
            match rise > 0.0 {
                true => below = height,
                false => above = height,
            }
            let secant = last.map(|(last_height, last_rise)| {
                height + rise * (height - last_height) / (last_rise - rise)
            });
            last = Some((height, rise));
            height = match (below.is_finite() && above.is_finite(), secant) {
                (false, _) => height + 2.0 * rise,
                (true, Some(secant)) if iteration % 3 != 2 && secant > below && secant < above => {
                    secant
                }
                (true, _) => (below + above) / 2.0,
            };
        }
        Ok(None)
    }
}

impl SensorGeometry for Arc<RangeDopplerGeometry> {
    fn identity(&self) -> String {
        self.identity.clone()
    }

    fn scene_point(&self) -> (f64, f64) {
        let grid = &self.annotation.grid;
        let middle_of = |place: fn(&GridPoint) -> f64| {
            grid.iter().map(place).fold(f64::NEG_INFINITY, f64::max) / 2.0
        };
        let (line, pixel) = (
            middle_of(|point| point.line),
            middle_of(|point| point.pixel),
        );
        let middle = nearest_point(grid, line, pixel);
        (middle.longitude, middle.latitude)
    }

    fn lowest_and_highest_ground(&self) -> (f64, f64) {
        // esa lists a point every 20 km, and valleys and peaks are between them
        const BEYOND_LISTED_METRES: f64 = 1000.0;
        let heights = || self.annotation.grid.iter().map(|point| point.height);
        (
            heights().fold(f64::INFINITY, f64::min) - BEYOND_LISTED_METRES,
            heights().fold(f64::NEG_INFINITY, f64::max) + BEYOND_LISTED_METRES,
        )
    }

    fn lowest_listed_height(&self) -> Option<f64> {
        // esa annotates lake geneva at 370 m and the sea at 0, which are heights above sea level
        let heights = self.annotation.grid.iter().map(|point| point.height);
        heights.min_by(f64::total_cmp)
    }

    fn level_model(
        &self,
        ratio: LevelRatio,
        _heights: &SensorHeights,
    ) -> Result<Box<dyn SensorModel>> {
        Ok(Box::new(RangeDopplerModel {
            geometry: Arc::clone(self),
            ratio,
        }))
    }
}

struct RangeDopplerModel {
    geometry: Arc<RangeDopplerGeometry>,
    ratio: LevelRatio,
}

impl SensorModel for RangeDopplerModel {
    fn pixel_lines(
        &self,
        points: &[(f64, f64)],
        heights: &SensorHeights,
    ) -> Result<Vec<Option<(f64, f64)>>> {
        let geometry = &self.geometry;
        let annotation = &geometry.annotation;
        let mut start = annotation.grid[annotation.grid.len() / 2].seconds;
        points
            .iter()
            .map(|&(longitude, latitude)| {
                let Some(height) = heights.height(longitude, latitude)? else {
                    return Ok(None);
                };
                let point = geometry.geocentric(longitude, latitude, height)?;
                let Some(crossing) = geometry.orbit.zero_doppler(point, start) else {
                    return Ok(None);
                };
                start = crossing.seconds;
                let ground = geometry.ground_range(crossing.seconds, crossing.slant_range);
                // annotated coordinates are at pixel centers
                let pixel = ground.metres / annotation.pixel_spacing + 0.5;
                let line = crossing.seconds / annotation.line_interval + 0.5;
                Ok(Some((pixel * self.ratio.column, line * self.ratio.row)))
            })
            .collect()
    }

    fn longitude_latitude(
        &self,
        pixel: f64,
        line: f64,
        heights: &SensorHeights,
    ) -> Result<Option<(f64, f64)>> {
        self.geometry
            .ground_point(pixel / self.ratio.column, line / self.ratio.row, heights)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use super::*;
    use crate::caps::{Crs, ValueKind};
    use crate::elements::RasterSrc;
    use crate::elements::sensor_heights::{
        Dem, DemGrid, DemInterpolation, DemOptions, SourceDemCells,
    };
    use crate::elements::sentinel1::Annotation;
    use crate::elements::sentinel1_files::ProductText;
    use terrano_core::{BandedRaster, Raster};

    fn geometry() -> Arc<RangeDopplerGeometry> {
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/sentinel1_fixture/annotation/iw-vv.xml");
        let annotation = Annotation::read(&ProductText::read(&file).unwrap()).unwrap();
        Arc::new(RangeDopplerGeometry::new(annotation.geometry, String::new()).unwrap())
    }

    fn model(ratio: LevelRatio) -> Box<dyn SensorModel> {
        geometry()
            .level_model(ratio, &SensorHeights::Constant(0.0))
            .unwrap()
    }

    const FULL_SIZE: LevelRatio = LevelRatio {
        column: 1.0,
        row: 1.0,
    };

    #[test]
    fn the_scene_point_is_in_the_middle_of_an_image_with_an_even_number_of_grid_lines() {
        let file = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("tests/sentinel1_fixture/annotation/iw-vv.xml");
        let annotation = Annotation::read(&ProductText::read(&file).unwrap()).unwrap();
        let mut annotation = annotation.geometry;
        // the lines left are 0, 4004, 8008 and 12012, and the pixels go from 0 to 26269
        annotation.grid.retain(|point| point.line < 16000.0);
        let geometry = RangeDopplerGeometry::new(annotation, String::new()).unwrap();
        let (longitude, latitude) = Arc::new(geometry).scene_point();
        let heights = SensorHeights::Constant(0.0);
        let found = model(FULL_SIZE).pixel_line(longitude, latitude, &heights);
        let (pixel, line) = found.unwrap().unwrap();
        assert!((pixel - 13135.0).abs() < 1000.0, "{pixel}");
        assert!((line - 6006.0).abs() < 2100.0, "{line}");
    }

    #[test]
    fn grid_points_have_the_annotated_range_and_time() {
        let geometry = geometry();
        assert_eq!(geometry.annotation.grid.len(), 105);
        for point in &geometry.annotation.grid {
            let ground = geometry
                .geocentric(point.longitude, point.latitude, point.height)
                .unwrap();
            let crossing = geometry.orbit.zero_doppler(ground, 10.0).unwrap();
            let range_error = crossing.slant_range - point.slant_range;
            let time_error = crossing.seconds - point.seconds;
            assert!(range_error.abs() < 1e-3, "{range_error} m at {point:?}");
            assert!(time_error.abs() < 5e-6, "{time_error} s at {point:?}");
        }
    }

    #[test]
    fn positions_match_sarsen() {
        let text = include_str!("../../tests/sentinel1_fixture/positions.json");
        let points: Vec<serde_json::Value> = serde_json::from_str(text).unwrap();
        let model = model(FULL_SIZE);
        let quarter = self::model(LevelRatio {
            column: 0.25,
            row: 0.25,
        });
        assert_eq!(points.len(), 60);
        for point in points {
            let value = |name: &str| point[name].as_f64().unwrap();
            let heights = SensorHeights::Constant(value("height"));
            let position = |model: &dyn SensorModel| {
                model
                    .pixel_line(value("longitude"), value("latitude"), &heights)
                    .unwrap()
                    .unwrap()
            };
            let (pixel, line) = position(model.as_ref());
            let pixel_error = pixel - (value("pixel_center") + 0.5);
            let line_error = line - (value("line_center") + 0.5);
            assert!(
                pixel_error.abs() < 1e-3 && line_error.abs() < 1e-3,
                "{pixel_error} pixels, {line_error} lines at {point}"
            );
            assert_eq!(position(quarter.as_ref()), (pixel / 4.0, line / 4.0));
        }
    }

    #[test]
    fn a_point_left_of_the_track_has_no_position() {
        let model = model(FULL_SIZE);
        let heights = SensorHeights::Constant(0.0);
        assert!(model.pixel_line(6.5, 46.3, &heights).unwrap().is_some());
        assert_eq!(model.pixel_line(-8.0, 46.3, &heights).unwrap(), None);
    }

    fn assert_returns(model: &dyn SensorModel, heights: &SensorHeights, positions: &[(f64, f64)]) {
        for &(pixel, line) in positions {
            let (longitude, latitude) = model
                .longitude_latitude(pixel, line, heights)
                .unwrap()
                .unwrap_or_else(|| panic!("no ground at {pixel}, {line}"));
            let back = model
                .pixel_line(longitude, latitude, heights)
                .unwrap()
                .unwrap();
            assert!(
                (back.0 - pixel).abs() < 1e-3 && (back.1 - line).abs() < 1e-3,
                "{back:?} from {pixel}, {line}"
            );
        }
    }

    #[test]
    fn the_ground_of_a_position_projects_back_to_it() {
        let corners = [
            (0.0, 0.0),
            (26270.0, 0.0),
            (0.0, 16682.0),
            (26270.0, 16682.0),
            (12345.6, 7890.1),
        ];
        for height in [-100.0, 0.0, 4000.0] {
            let heights = SensorHeights::Constant(height);
            assert_returns(model(FULL_SIZE).as_ref(), &heights, &corners);
        }
    }

    #[test]
    fn positions_over_steep_ground_project_back_too() {
        // ridges 2000 m high and 5 km apart, steeper than the radar's line of sight on the side facing it
        let (columns, rows, cell) = (900, 900, 1.0 / 1800.0);
        let values = (0..rows * columns)
            .map(|index| {
                let along = (index % columns) as f64 * cell * 1800.0 / 60.0;
                1000.0 * (1.0 + (along * std::f64::consts::PI).sin())
            })
            .collect();
        let raster = Raster::from_vec(columns, rows, values, cell, f64::NAN).unwrap();
        let source = RasterSrc::new(
            BandedRaster::new(vec![raster]).unwrap(),
            7.6,
            46.8,
            Crs::wgs84(),
            ValueKind::Continuous,
        );
        let dem = Dem::new(
            DemGrid::of_source(&source).unwrap(),
            &Crs::parse_projicio("EPSG:4979").unwrap(),
            DemOptions {
                interpolation: DemInterpolation::Bilinear,
                missing_value: Some(0.0),
                height: 0.0,
                height_scale: 1.0,
            },
            geometry().scene_point(),
        )
        .unwrap();
        let cells = SourceDemCells::new(&source).unwrap();
        let heights = SensorHeights::Dem {
            dem: &dem,
            cells: &cells,
        };
        let positions: Vec<(f64, f64)> = (0..200)
            .map(|index| (17000.0 + 10.3 * f64::from(index), 9500.0))
            .collect();
        assert_returns(model(FULL_SIZE).as_ref(), &heights, &positions);
    }
}
