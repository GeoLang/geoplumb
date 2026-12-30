use geoplumb::Bbox;
use geoplumb::two_groups::{SplitCells, split_at_the_gap, split_water_from_land};

use crate::training::{Trained, TrainingChain};

#[derive(Debug, Clone, Copy)]
pub(crate) enum SplitCellsInto {
    WaterAndLand,
    TwoGroups,
}

fn threshold_report(kind: &str, split: &SplitCells) -> String {
    let SplitCells {
        threshold,
        separability,
        low,
        high,
        second_threshold,
    } = split;
    let second = second_threshold.map_or(String::new(), |second| {
        format!(", the cells above have two groups themselves, split at {second}")
    });
    format!(
        "{kind} threshold {threshold}, separability {separability:.3}: {} cells below with mean {:.3}, {} above with mean {:.3}{second}",
        low.cells, low.mean, high.cells, high.mean
    )
}

pub(crate) fn find_threshold(
    chain: &TrainingChain,
    region: Bbox,
    groups: SplitCellsInto,
) -> Result<Trained<SplitCells>, String> {
    let kind = match groups {
        SplitCellsInto::WaterAndLand => "water_map",
        SplitCellsInto::TwoGroups => "automatic_threshold",
    };
    chain.read_or_train(kind, format_args!("{region:?}"), async |engine, node| {
        let split = match groups {
            SplitCellsInto::WaterAndLand => split_water_from_land(engine, node, region).await?,
            SplitCellsInto::TwoGroups => split_at_the_gap(engine, node, region).await?,
        };
        Ok(Trained {
            report: threshold_report(kind, &split),
            element: split,
        })
    })
}
