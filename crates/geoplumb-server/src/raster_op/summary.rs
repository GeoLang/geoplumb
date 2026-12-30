use std::collections::HashMap;
use std::fs::File;

use geoplumb::elements::TREND_BAND_NAMES;
use geoplumb::elements::tasseled_cap::TASSELED_CAP_BAND_NAMES;
use geoplumb::export::{COG_TILE_PX, ExportGrid};
use geoplumb::{Crs, VectorFeature};
use projicio_core::{Coord3d, Transform};
use serde::Serialize;
use terrano_core::{CogReader, GridCell};
use topoi_core::geojson::FeatureGeometry;
use topoi_core::{Coord, LineString};

use super::class_statistics::StatisticsOfClass;
use super::from_examples::{CheckedClass, TrainingReport};
use super::measures_metres;
use super::report::ReportValue;

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum RasterOpSummary {
    Classes {
        areas: Vec<ClassArea>,
        other_square_metres: f64,
        #[serde(skip_serializing_if = "Option::is_none")]
        training: Option<TrainingReport>,
    },
    // the table has a row for each class of the check places and a column for each of the map, in the order of classes
    Accuracy {
        right_share: f64,
        // none when there is one class
        kappa: Option<f64>,
        cells: u64,
        places: usize,
        classes: Vec<CheckedClass>,
        table: Vec<Vec<u64>>,
        notes: Vec<String>,
    },
    Objects {
        count: usize,
        areas: Vec<ClassArea>,
        training: Option<TrainingReport>,
    },
    Buildings {
        count: usize,
        square_metres: f64,
        notes: Vec<String>,
    },
    // a band without any value is null
    Values {
        bands: Vec<Option<BandValues>>,
        #[serde(flatten)]
        shown: Option<ShownBands>,
    },
    // rises are positive, net is fill minus cut
    HeightChange {
        cut_cubic_metres: f64,
        fill_cubic_metres: f64,
        net_cubic_metres: f64,
        lowered_square_metres: f64,
        raised_square_metres: f64,
        unchanged_square_metres: f64,
        lowest: f64,
        highest: f64,
    },
    ClassStatistics {
        classes: Vec<StatisticsOfClass>,
    },
    Features {
        count: usize,
        length_metres: Option<f64>,
        cost: Option<f64>,
        walking_seconds: Option<f64>,
    },
    Report {
        values: Vec<ReportValue>,
        notes: Vec<String>,
        #[serde(flatten)]
        shown: Option<ShownBands>,
    },
}

impl RasterOpSummary {
    pub(super) fn report<Note: Into<String>>(
        values: Vec<ReportValue>,
        notes: Vec<Note>,
    ) -> RasterOpSummary {
        RasterOpSummary::Report {
            values,
            notes: notes.into_iter().map(Into::into).collect(),
            shown: None,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ShownBands {
    pub band_names: Vec<&'static str>,
    pub first_band_drawn_as: FirstBandDrawnAs,
}

impl ShownBands {
    pub(crate) fn of_a_trend() -> ShownBands {
        ShownBands {
            band_names: TREND_BAND_NAMES.to_vec(),
            first_band_drawn_as: FirstBandDrawnAs::FallAndRise,
        }
    }

    pub(super) fn of_the_tasseled_cap() -> ShownBands {
        ShownBands {
            band_names: TASSELED_CAP_BAND_NAMES.to_vec(),
            first_band_drawn_as: FirstBandDrawnAs::Values,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum FirstBandDrawnAs {
    FallAndRise,
    Values,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ClassArea {
    pub value: f64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    pub square_metres: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct BandValues {
    pub lowest: f64,
    pub highest: f64,
    pub mean: f64,
}

fn minus(a: Coord3d, b: Coord3d) -> Coord3d {
    Coord3d::new(a.x - b.x, a.y - b.y, a.z - b.z)
}

fn length(v: Coord3d) -> f64 {
    v.x.hypot(v.y).hypot(v.z)
}

enum Ground {
    // the crs units are metres on the ground
    Metres,
    OnEarth(Box<EarthTransforms>),
}

struct EarthTransforms {
    to_lonlat: Transform,
    to_geocentric: Transform,
}

impl Ground {
    fn of(crs: &Crs) -> Result<Ground, String> {
        match measures_metres(crs)? {
            true => Ok(Ground::Metres),
            false => Ground::on_earth(crs),
        }
    }

    fn on_earth(crs: &Crs) -> Result<Ground, String> {
        let transform = |from: &str, to: &str| Transform::new(from, to).map_err(|e| e.to_string());
        Ok(Ground::OnEarth(Box::new(EarthTransforms {
            to_lonlat: transform(&crs.transform_input(), &Crs::wgs84().transform_input())?,
            to_geocentric: transform("EPSG:4979", "EPSG:4978")?,
        })))
    }

    fn place(&self, x: f64, y: f64) -> Result<Coord3d, String> {
        let point = Coord3d::new(x, y, 0.0);
        match self {
            Ground::Metres => Ok(point),
            Ground::OnEarth(transforms) => transforms
                .to_lonlat
                .convert(point)
                .and_then(|lonlat| {
                    transforms
                        .to_geocentric
                        .convert(Coord3d { z: 0.0, ..lonlat })
                })
                .map_err(|e| format!("the point {x}, {y} has no place on earth: {e}")),
        }
    }

    fn cell_square_metres(&self, x: f64, y: f64, side: f64) -> Result<f64, String> {
        if matches!(self, Ground::Metres) {
            return Ok(side * side);
        }
        let half = side / 2.0;
        let across = minus(self.place(x + half, y)?, self.place(x - half, y)?);
        let down = minus(self.place(x, y - half)?, self.place(x, y + half)?);
        Ok(length(Coord3d::new(
            across.y * down.z - across.z * down.y,
            across.z * down.x - across.x * down.z,
            across.x * down.y - across.y * down.x,
        )))
    }

    fn line_metres(&self, line: &LineString) -> Result<f64, String> {
        let places = line
            .coords()
            .iter()
            .map(|Coord { x, y }| self.place(*x, *y))
            .collect::<Result<Vec<_>, _>>()?;
        Ok(places
            .windows(2)
            .map(|ends| length(minus(ends[1], ends[0])))
            .sum())
    }
}

pub(super) fn summary_of_features(
    features: &[VectorFeature],
    crs: &Crs,
) -> Result<RasterOpSummary, String> {
    let ground = Ground::of(crs)?;
    let mut length_metres = None;
    for feature in features {
        let lines = match &feature.geometry {
            FeatureGeometry::LineString(line) => std::slice::from_ref(line),
            FeatureGeometry::MultiLineString(lines) => lines.linestrings(),
            _ => continue,
        };
        for line in lines {
            *length_metres.get_or_insert(0.0) += ground.line_metres(line)?;
        }
    }
    let total = |property: &str| match features {
        [only] => only.properties.get(property)?.as_f64(),
        _ => None,
    };
    Ok(RasterOpSummary::Features {
        count: features.len(),
        length_metres,
        cost: total("cost"),
        walking_seconds: total("walking_time"),
    })
}

#[derive(Default)]
struct ClassAreas {
    square_metres: HashMap<u64, f64>,
    other_square_metres: f64,
}

impl ClassAreas {
    fn add(&mut self, value: f64, square_metres: f64) {
        // a raster of measurements opened as classes can have a value for every cell
        const MOST_VALUES_COUNTED: usize = 65536;
        // -0 and 0 have different bits
        let bits = (value + 0.0).to_bits();
        if let Some(area) = self.square_metres.get_mut(&bits) {
            *area += square_metres;
        } else if self.square_metres.len() < MOST_VALUES_COUNTED {
            self.square_metres.insert(bits, square_metres);
        } else {
            self.other_square_metres += square_metres;
        }
    }

    fn summary(
        self,
        name: impl Fn(f64) -> Option<String>,
        training: Option<TrainingReport>,
    ) -> RasterOpSummary {
        const MOST_VALUES_LISTED: usize = 256;
        let mut areas: Vec<ClassArea> = self
            .square_metres
            .into_iter()
            .map(|(bits, square_metres)| {
                let value = f64::from_bits(bits);
                ClassArea {
                    value,
                    name: name(value),
                    square_metres,
                }
            })
            .collect();
        areas.sort_by(|a, b| {
            b.square_metres
                .total_cmp(&a.square_metres)
                .then(a.value.total_cmp(&b.value))
        });
        let not_listed = areas.split_off(areas.len().min(MOST_VALUES_LISTED));
        areas.sort_by(|a, b| a.value.total_cmp(&b.value));
        RasterOpSummary::Classes {
            areas,
            other_square_metres: self.other_square_metres
                + not_listed
                    .iter()
                    .map(|area| area.square_metres)
                    .sum::<f64>(),
            training,
        }
    }
}

pub(super) struct RunningValues {
    lowest: f64,
    highest: f64,
    sum: f64,
    count: u64,
}

impl RunningValues {
    pub(super) const NONE: RunningValues = RunningValues {
        lowest: f64::INFINITY,
        highest: f64::NEG_INFINITY,
        sum: 0.0,
        count: 0,
    };

    pub(super) fn add(&mut self, value: f64) {
        self.lowest = self.lowest.min(value);
        self.highest = self.highest.max(value);
        self.sum += value;
        self.count += 1;
    }

    pub(super) fn summary(&self) -> Option<BandValues> {
        (self.count > 0).then_some(BandValues {
            lowest: self.lowest,
            highest: self.highest,
            mean: self.sum / self.count as f64,
        })
    }
}

pub(super) fn for_each_value(
    file: File,
    mut visit: impl FnMut(usize, GridCell, f64),
) -> Result<(), terrano_core::Error> {
    let reader = CogReader::open(file)?;
    let (width, height) = (reader.levels()[0].width, reader.levels()[0].height);
    for first_row in (0..height).step_by(COG_TILE_PX) {
        let rows = COG_TILE_PX.min(height - first_row);
        let strip = reader.read_window_bands(0, 0, first_row, width, rows)?;
        for (band, cells) in strip.bands().iter().enumerate() {
            for (index, &value) in cells.data().iter().enumerate() {
                if !cells.is_nodata(value) {
                    let cell = GridCell {
                        row: first_row + index / width,
                        column: index % width,
                    };
                    visit(band, cell, value);
                }
            }
        }
    }
    Ok(())
}

pub(super) fn square_metres_of_a_cell_by_row(
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<Vec<f64>, String> {
    cell_areas_by_row(&Ground::of(crs)?, grid)
}

fn cell_areas_by_row(ground: &Ground, grid: &ExportGrid) -> Result<Vec<f64>, String> {
    let bbox = grid.bbox();
    let middle_column = (bbox.min_x + bbox.max_x) / 2.0;
    (0..grid.rows)
        .map(|row| {
            let y = grid.origin_y - (row as f64 + 0.5) * grid.pixel_size;
            ground.cell_square_metres(middle_column, y, grid.pixel_size)
        })
        .collect()
}

pub(super) fn summary_of_height_change(
    file: File,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<RasterOpSummary, String> {
    // a square metre of utm is up to 0.08 % larger on the ground, which a volume of earth is paid by
    let cell_square_metres = cell_areas_by_row(&Ground::on_earth(crs)?, grid)?;
    let [mut cut, mut fill, mut lowered, mut raised, mut unchanged] = [0.0; 5];
    let (mut lowest, mut highest) = (0f64, 0f64);
    for_each_value(file, |_, GridCell { row, .. }, metres| {
        let square_metres = cell_square_metres[row];
        let cubic_metres = metres * square_metres;
        lowest = lowest.min(metres);
        highest = highest.max(metres);
        if metres < 0.0 {
            cut -= cubic_metres;
            lowered += square_metres;
        } else if metres > 0.0 {
            fill += cubic_metres;
            raised += square_metres;
        } else {
            unchanged += square_metres;
        }
    })
    .map_err(|e| e.to_string())?;
    Ok(RasterOpSummary::HeightChange {
        cut_cubic_metres: cut,
        fill_cubic_metres: fill,
        net_cubic_metres: fill - cut,
        lowered_square_metres: lowered,
        raised_square_metres: raised,
        unchanged_square_metres: unchanged,
        lowest,
        highest,
    })
}

pub(super) fn summary_of_classes(
    file: File,
    name: impl Fn(f64) -> Option<String>,
    crs: &Crs,
    grid: &ExportGrid,
    training: Option<TrainingReport>,
) -> Result<RasterOpSummary, String> {
    let cell_square_metres = square_metres_of_a_cell_by_row(crs, grid)?;
    let mut areas = ClassAreas::default();
    for_each_value(file, |_, GridCell { row, .. }, value| {
        areas.add(value, cell_square_metres[row]);
    })
    .map_err(|e| e.to_string())?;
    Ok(areas.summary(name, training))
}

pub(crate) fn summary_of_values(
    file: File,
    bands: u16,
    shown: Option<ShownBands>,
) -> Result<RasterOpSummary, String> {
    let mut running: Vec<RunningValues> = (0..bands).map(|_| RunningValues::NONE).collect();
    for_each_value(file, |band, _, value| {
        // the mean of a band with an infinite value is infinite, and json has no infinity
        if !value.is_finite() {
            return;
        }
        running[band].add(value);
    })
    .map_err(|e| e.to_string())?;
    Ok(RasterOpSummary::Values {
        bands: running.iter().map(RunningValues::summary).collect(),
        shown,
    })
}
