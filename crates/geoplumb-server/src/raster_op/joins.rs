use std::sync::Arc;

use geoplumb::caps::{BandDtypes, Dtype, ValueKind};
use geoplumb::elements::{
    Cast, Mosaic, Pansharpen, StackedBands, SunIncidence, SunIncidenceBand, projected_envelope,
};
use geoplumb::{Bbox, Graph, NodeId, Source};
use terrano_core::{SampleFormat, SunPosition};

use super::OpenedRaster;
use super::graph_ops::GraphOpInputs;
use super::other_rasters::{HeightUnit, OtherRasters, RasterId};
use super::sheets::Sheets;

// in the crs of the first raster
pub(super) fn extent_of_all(
    raster: &OpenedRaster,
    ids: &[RasterId],
    others: &OtherRasters,
) -> Result<Bbox, String> {
    ids.iter().try_fold(raster.extent, |extent, id| {
        let other = &others.get(id).raster;
        if other.bands != raster.bands {
            return Err(format!(
                "the first raster has {} bands and another one {}, and one raster has the same bands everywhere",
                raster.bands, other.bands
            ));
        }
        let of_other = match other.crs == raster.crs {
            true => other.extent,
            false => projected_envelope(&other.crs, &raster.crs, &other.extent)
                .map_err(|e| e.to_string())?,
        };
        Ok(extent.union(&of_other))
    })
}

fn float_of(formats: impl IntoIterator<Item = SampleFormat>) -> Dtype {
    let fits_f32 = |format: SampleFormat| {
        matches!(
            format,
            SampleFormat::U8
                | SampleFormat::I8
                | SampleFormat::U16
                | SampleFormat::I16
                | SampleFormat::F32
        )
    };
    match formats.into_iter().all(fits_f32) {
        true => Dtype::F32,
        false => Dtype::F64,
    }
}

enum Sheet {
    OnTheCells(Arc<dyn Source>),
    Resampled(NodeId),
}

fn sheets_as_one(graph: &mut Graph, sheets: Vec<Arc<dyn Source>>) -> Vec<NodeId> {
    match Sheets::new(&sheets) {
        Some(one) => vec![graph.add_source(Box::new(one))],
        None => {
            let sheets = sheets.into_iter();
            sheets.map(|sheet| graph.add_shared_source(sheet)).collect()
        }
    }
}

pub(super) fn add_mosaic(
    graph: &mut Graph,
    inputs: &GraphOpInputs<'_>,
    ids: &[RasterId],
) -> Result<NodeId, String> {
    // sheets outside the region have no cells in it
    let reached = ids.iter().filter_map(|id| inputs.others.get(id).ok());
    let reached: Vec<_> = reached.collect();
    let formats = reached.iter().flat_map(|other| other.formats.iter());
    let dtype = float_of(formats.chain(&inputs.formats).copied());
    let mut sheets = vec![match inputs.is_the_rasters {
        true => Sheet::OnTheCells(Arc::clone(inputs.first_source)),
        false => Sheet::Resampled(inputs.first),
    }];
    for other in reached {
        sheets.push(match other.on_the_cells() {
            Some(source) => Sheet::OnTheCells(source),
            None => Sheet::Resampled(other.add_to(graph, inputs.work_area)),
        });
    }
    let mut nodes = Vec::new();
    let mut on_the_cells = Vec::new();
    for sheet in sheets {
        match sheet {
            Sheet::OnTheCells(source) => on_the_cells.push(source),
            // an earlier sheet lies over a later one
            Sheet::Resampled(node) => {
                nodes.extend(sheets_as_one(graph, std::mem::take(&mut on_the_cells)));
                nodes.push(node);
            }
        }
    }
    nodes.extend(sheets_as_one(graph, on_the_cells));
    let nodes: Vec<NodeId> = nodes
        .into_iter()
        .map(|node| graph.add_transform(node, Box::new(Cast::new(BandDtypes::from(dtype)))))
        .collect();
    Ok(match nodes.as_slice() {
        [only] => *only,
        nodes => graph.add_fanin(nodes, Box::new(Mosaic::default())),
    })
}

pub(super) fn add_stack<'a>(
    graph: &mut Graph,
    inputs: &GraphOpInputs<'_>,
    ids: impl IntoIterator<Item = (&'a RasterId, ValueKind)>,
) -> Result<NodeId, String> {
    let mut nodes = vec![inputs.first];
    let mut formats = inputs.formats.clone();
    let mut kinds = vec![ValueKind::Continuous; formats.len()];
    for (id, kind) in ids {
        let other = inputs.others.get(id)?;
        nodes.push(other.add_to(graph, inputs.work_area));
        formats.extend(&other.formats);
        kinds.extend(other.formats.iter().map(|_| kind));
    }
    // each band of the result is computed, and 40 bands of 4000 columns need 5 GiB
    const MOST_BANDS: usize = 64;
    if kinds.len() > MOST_BANDS {
        return Err(format!(
            "the result would have {} bands, and the most is {MOST_BANDS}",
            kinds.len()
        ));
    }
    let stacked = StackedBands::new(kinds, float_of(formats));
    Ok(graph.add_fanin(&nodes, Box::new(stacked)))
}

pub(super) fn check_colour_image(
    raster: &OpenedRaster,
    colours: &OpenedRaster,
) -> Result<(), String> {
    if raster.crs != colours.crs {
        return Err(format!(
            "the black and white band is in {} and the colour image in {}: put one into the system of the other with reproject first",
            raster.crs, colours.crs
        ));
    }
    let (fine, coarse) = (
        raster.source.grid().base_resolution,
        colours.source.grid().base_resolution,
    );
    if fine > coarse {
        return Err(format!(
            "the cells of the black and white band are {fine} and larger than those of the colour image, {coarse}: swap the two rasters"
        ));
    }
    Ok(())
}

pub(super) fn add_pansharpen(
    graph: &mut Graph,
    inputs: &GraphOpInputs<'_>,
    colours: &RasterId,
) -> Result<NodeId, String> {
    let colours = inputs.others.get(colours)?;
    let bands = colours.formats.len() as u16;
    let colours = colours.add_own_cells_to(graph, &inputs.work_area.crs.0);
    Ok(graph.add_fanin(&[inputs.first, colours], Box::new(Pansharpen::new(bands))))
}

pub(super) fn add_sun_incidence(
    graph: &mut Graph,
    inputs: &GraphOpInputs<'_>,
    dem: &RasterId,
    unit: Option<HeightUnit>,
    sun: SunPosition,
) -> Result<NodeId, String> {
    let dem = inputs.others.get(dem)?;
    let heights = dem.add_own_cells_to(graph, &inputs.work_area.crs.0);
    let heights = dem.in_metres(graph, heights, unit);
    let incidence = graph.add_transform(heights, Box::new(SunIncidence::new(sun)));
    let bands = inputs.formats.len() as u16;
    Ok(graph.add_fanin(
        &[inputs.first, incidence],
        Box::new(SunIncidenceBand::new(bands)),
    ))
}
