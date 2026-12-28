use std::collections::BTreeMap;

use geoplumb::elements::ValueOfClass;
use geoplumb::export::ExportGrid;
use geoplumb::{Chunk, Crs, Engine, NodeId};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};

use super::features::strips;
use super::summary::square_metres_of_a_cell_by_row;

const MOST_CLASSES: usize = 1000;

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum ClassStatistic {
    #[default]
    Mean,
    Min,
    Max,
    Sum,
    StandardDeviation,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize)]
pub struct StatisticsOfClass {
    pub value: f64,
    pub square_metres: f64,
    pub mean: f64,
    pub lowest: f64,
    pub highest: f64,
    pub standard_deviation: f64,
    pub sum: f64,
}

impl StatisticsOfClass {
    fn statistic(&self, statistic: ClassStatistic) -> f64 {
        match statistic {
            ClassStatistic::Mean => self.mean,
            ClassStatistic::Min => self.lowest,
            ClassStatistic::Max => self.highest,
            ClassStatistic::Sum => self.sum,
            ClassStatistic::StandardDeviation => self.standard_deviation,
        }
    }
}

struct Running {
    count: f64,
    mean: f64,
    squares: f64,
    lowest: f64,
    highest: f64,
    square_metres: f64,
}

impl Running {
    const EMPTY: Running = Running {
        count: 0.0,
        mean: 0.0,
        squares: 0.0,
        lowest: f64::INFINITY,
        highest: f64::NEG_INFINITY,
        square_metres: 0.0,
    };

    // welford 1962, since a sum of squares of large values loses their differences
    fn add(&mut self, value: f64, square_metres: f64) {
        self.count += 1.0;
        let from_mean = value - self.mean;
        self.mean += from_mean / self.count;
        self.squares += from_mean * (value - self.mean);
        self.lowest = self.lowest.min(value);
        self.highest = self.highest.max(value);
        self.square_metres += square_metres;
    }
}

// the node has the measured band and then the band of codes
pub(super) async fn statistics_by_class(
    engine: &Engine,
    node: NodeId,
    crs: &Crs,
    grid: &ExportGrid,
) -> Result<Vec<StatisticsOfClass>, String> {
    let square_metres_by_row = square_metres_of_a_cell_by_row(crs, grid)?;
    let mut by_class: BTreeMap<i64, Running> = BTreeMap::new();
    let mut first_row = 0;
    for strip in strips(grid) {
        let pulled = engine.pull(node, strip).await.and_then(Chunk::into_raster);
        let pulled = pulled.map_err(|e| e.to_string())?.crop_to(&strip.bbox);
        let band = |index: usize| {
            let band = pulled.bands.band(index).expect("the node has two bands");
            band.to_raster().map_err(|e| e.to_string())
        };
        let (measured, codes) = (band(0)?, band(1)?);
        for (index, (&value, &code)) in measured.data().iter().zip(codes.data()).enumerate() {
            if !value.is_finite() || !code.is_finite() {
                continue;
            }
            if code.fract() != 0.0 {
                return Err(format!(
                    "the raster of classes has the value {code}, and classes are whole numbers"
                ));
            }
            let running = by_class.entry(code as i64).or_insert(Running::EMPTY);
            running.add(value, square_metres_by_row[first_row + index / grid.cols]);
        }
        if by_class.len() > MOST_CLASSES {
            return Err(format!(
                "the raster of classes has more than {MOST_CLASSES} values, which is the most: make fewer with reclassify"
            ));
        }
        first_row += measured.height();
    }
    if by_class.is_empty() {
        return Err("no cell has a value in both rasters".to_string());
    }
    Ok(by_class
        .into_iter()
        .map(|(code, running)| StatisticsOfClass {
            value: code as f64,
            square_metres: running.square_metres,
            mean: running.mean,
            lowest: running.lowest,
            highest: running.highest,
            standard_deviation: (running.squares / running.count).sqrt(),
            sum: running.mean * running.count,
        })
        .collect())
}

pub(super) fn painted(classes: &[StatisticsOfClass], statistic: ClassStatistic) -> ValueOfClass {
    let values = classes
        .iter()
        .map(|class| (class.value as i64, class.statistic(statistic)));
    ValueOfClass::new(values.collect())
}
