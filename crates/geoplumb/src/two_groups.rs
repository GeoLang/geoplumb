use serde::{Deserialize, Serialize};
use terrano_core::{FEWEST_CELLS_OF_A_PEAK, GroupOfValues, Histogram, NoWaterFound, TwoGroups};

use crate::elements::MapAlgebra;
use crate::elements::algebra::AlgebraOp;
use crate::elements::hydrology::check_region;
use crate::engine::Engine;
use crate::error::{Error, Result};
use crate::graph::NodeId;
use crate::window::{Bbox, WindowReq};
use crate::zonal::for_each_tile;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct CellGroup {
    pub cells: u64,
    pub mean: f64,
}

impl From<GroupOfValues> for CellGroup {
    fn from(group: GroupOfValues) -> CellGroup {
        CellGroup {
            cells: group.count,
            mean: group.mean,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct SplitCells {
    // the lowest value of the high group
    pub threshold: f64,
    // the share of the variance that is between the groups, 0 to 1
    pub separability: f64,
    pub low: CellGroup,
    pub high: CellGroup,
    // of water alone, splits the wet cells once more
    pub second_threshold: Option<f64>,
}

impl SplitCells {
    fn new(groups: TwoGroups, second_threshold: Option<f64>) -> SplitCells {
        SplitCells {
            threshold: groups.threshold,
            separability: groups.separability,
            low: groups.low.into(),
            high: groups.high.into(),
            second_threshold,
        }
    }
}

pub fn at_threshold(threshold: f64) -> MapAlgebra {
    // 1 from the threshold on and 0 below it
    MapAlgebra::new(AlgebraOp::Reclassify(vec![
        (f64::NEG_INFINITY, threshold, 0.0),
        (threshold, f64::INFINITY, 1.0),
    ]))
}

async fn for_each_value(
    engine: &Engine,
    node: NodeId,
    region: Bbox,
    mut visit: impl FnMut(f64),
) -> Result<()> {
    check_region("threshold", &region)?;
    let window = WindowReq {
        bbox: region,
        resolution: engine.grid(node).base_resolution,
        time: None,
    };
    for_each_tile(engine, node, &window, |tile| {
        if tile.bands.band_count() != 1 {
            return Err(Error::Threshold(format!(
                "a threshold splits one band and this raster has {}, pick one with bandmath",
                tile.bands.band_count()
            )));
        }
        let values = tile.valid_pixels()?.values_by_pixel;
        values.into_iter().for_each(&mut visit);
        Ok(())
    })
    .await
}

pub async fn split_at_the_gap(engine: &Engine, node: NodeId, region: Bbox) -> Result<SplitCells> {
    let (mut lowest, mut highest) = (f64::INFINITY, f64::NEG_INFINITY);
    for_each_value(engine, node, region, |value| {
        lowest = lowest.min(value);
        highest = highest.max(value);
    })
    .await?;
    if lowest >= highest {
        return Err(Error::Threshold(
            "the raster has fewer than two different values here".into(),
        ));
    }
    let mut histogram = Histogram::new(lowest, highest)?;
    for_each_value(engine, node, region, |value| histogram.add(value)).await?;
    let groups = histogram.two_groups().ok_or_else(|| {
        Error::Threshold(format!(
            "the values do not form two clear groups, so there is no gap to split them at. A group needs {FEWEST_CELLS_OF_A_PEAK} cells of about the same value and one cell in a thousand"
        ))
    })?;
    Ok(SplitCells::new(groups, None))
}

pub async fn split_water_from_land(
    engine: &Engine,
    node: NodeId,
    region: Bbox,
) -> Result<SplitCells> {
    let mut histogram = Histogram::new(-1.0, 1.0)?;
    let (mut cells, mut outside) = (0u64, 0u64);
    for_each_value(engine, node, region, |value| {
        cells += 1;
        outside += u64::from(value.abs() > 1.0);
        histogram.add(value);
    })
    .await?;
    if cells == 0 {
        return Err(Error::Threshold("the raster has no values here".into()));
    }
    // reflectance of dark water can be below 0, which puts the index of a few cells outside
    if 2 * outside > cells {
        return Err(Error::Threshold(
            "a water index goes from -1 to 1, and most values here are outside. For an image, set its green and its infrared band".into(),
        ));
    }
    let found = histogram.water_and_land().map_err(|reason| {
        Error::Threshold(match reason {
            NoWaterFound::OneGroup => format!(
                "no water was found: the index does not form two clear groups. There is no water here, or nothing but water, or too little of it, since {FEWEST_CELLS_OF_A_PEAK} cells of about the same index and one cell in a thousand are needed, or a city or a wetland blurs the shore. Choose an area with more of the shore in it, or set the lowest index of water"
            ),
            NoWaterFound::WetterGroupIsDry { threshold } => format!(
                "no water was found: the index of open water is above 0, and the mean of the wetter of the two groups here is below it. If that group is water, set the lowest index of water to {threshold:.3}. Brown water differs more from land with shortwave infrared than with near infrared"
            ),
        })
    })?;
    Ok(SplitCells::new(found.groups, found.second_threshold))
}
