use crate::bands::RasterBands;
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, SetField,
    ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::elements::solar::EarthPositions;
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{
    GridCell, Raster, breach_depressions, fill_sinks, flow_accumulation, flow_direction,
    multiple_flow_accumulation, stream_order, watershed,
};
use topoi_core::Coord;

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
pub enum DepressionRouting {
    Fill,
    #[default]
    Breach,
}

pub(crate) fn projected_dem(crs: &Crs, output: ValueKind) -> Constraint {
    Constraint::pinned_value_kind_and_dtype(
        CapsSet::one(CapsPattern::Raster(RasterPattern {
            bands: SetField::one(1),
            crs: SetField::one(crs.clone()),
            value_kinds: SetField::one(BandKinds::from(ValueKind::Continuous)),
            ..RasterPattern::default()
        })),
        output,
        Dtype::F64,
    )
}

pub(crate) fn check_crs_and_region(element: &str, crs: &Crs, region: &Bbox) -> Result<()> {
    let geographic = crs
        .is_geographic()
        .map_err(|e| Error::InvalidGraph(format!("{element}: {e}")))?;
    // d8 distances in degrees differ between the two axes
    if geographic {
        return Err(Error::InvalidGraph(format!(
            "{element} needs a projected crs, {crs} is longitude and latitude"
        )));
    }
    check_region(element, region)
}

pub(crate) fn check_ground_distances(element: &str, crs: &Crs) -> Result<()> {
    if *crs == Crs::web_mercator() {
        return Err(Error::InvalidGraph(format!(
            "{element} needs ground distances, and those of web mercator are too long by \
             1 / cos(latitude), so name another projected crs such as a utm zone"
        )));
    }
    Ok(())
}

pub(crate) fn cell_center(out: &WindowReq, cell: &GridCell) -> Coord {
    Coord::new(
        out.bbox.min_x + (cell.column as f64 + 0.5) * out.resolution,
        out.bbox.max_y - (cell.row as f64 + 0.5) * out.resolution,
    )
}

pub(crate) fn check_ground_scale(element: &str, crs: &Crs, region: &Bbox) -> Result<()> {
    // utm is 3.5 % off 15 degrees from its middle, and world mercator 45 % in the alps
    const MOST_STRETCH: f64 = 0.05;
    const METRES: f64 = 100.0;
    let side = METRES / crs.metres_per_unit()?;
    let middle = EarthPositions::new(crs)?.cell(
        (region.min_x + region.max_x) / 2.0,
        (region.min_y + region.max_y) / 2.0,
        side,
    )?;
    for offset in [middle.to_next_column, middle.to_next_row] {
        let on_the_ground = offset.east.hypot(offset.north);
        if (METRES / on_the_ground - 1.0).abs() > MOST_STRETCH {
            return Err(Error::InvalidGraph(format!(
                "{element} needs ground distances, and {METRES} m in {crs} are {on_the_ground:.0} m on the ground in the middle of the region, so name another projected crs such as a utm zone"
            )));
        }
    }
    Ok(())
}

pub(crate) fn check_region(element: &str, region: &Bbox) -> Result<()> {
    let edges = [region.min_x, region.min_y, region.max_x, region.max_y];
    let has_area = region.min_x < region.max_x && region.min_y < region.max_y;
    if !(edges.iter().all(|edge| edge.is_finite()) && has_area) {
        return Err(Error::InvalidGraph(format!(
            "{element} region {edges:?} is not min_x, min_y, max_x, max_y of a finite box with area"
        )));
    }
    Ok(())
}

pub(crate) fn drained_dem(
    out: &WindowReq,
    input: &Chunk,
    data_bounds: Option<Bbox>,
    depressions: DepressionRouting,
) -> Result<RasterChunk> {
    // fill_sinks seeds its flood at the raster edge
    let dem = input.raster()?.crop_to(&out.bbox);
    let elevations = dem.band_within(0, data_bounds)?;
    let drained = match depressions {
        DepressionRouting::Fill => fill_sinks(&elevations),
        DepressionRouting::Breach => fill_sinks(&breach_depressions(&elevations)),
    };
    Ok(RasterChunk {
        bands: RasterBands::from_rasters(vec![drained]).expect("one band"),
        ..dem
    })
}

pub(crate) fn drained_flow_directions(
    out: &WindowReq,
    input: &Chunk,
    data_bounds: Option<Bbox>,
    depressions: DepressionRouting,
) -> Result<RasterChunk> {
    let drained = drained_dem(out, input, data_bounds, depressions)?;
    let directions = flow_direction(&*drained.bands.band(0).expect("one band").to_raster()?);
    Ok(RasterChunk {
        bands: RasterBands::from_rasters(vec![directions]).expect("one band"),
        ..drained
    })
}

fn contributing_area(upstream_cells: &Raster, resolution: f64) -> Raster {
    let cell_area = resolution * resolution;
    // terrano's accumulations count upstream cells without the cell itself
    let values = upstream_cells
        .data()
        .iter()
        .map(|&count| {
            if upstream_cells.is_nodata(count) {
                count
            } else {
                (count + 1.0) * cell_area
            }
        })
        .collect();
    Raster::from_vec(
        upstream_cells.width(),
        upstream_cells.height(),
        values,
        upstream_cells.cell_size,
        upstream_cells.nodata,
    )
    .expect("same dimensions as the accumulation")
}

pub(crate) fn with_band(grid: RasterChunk, band: Raster) -> Chunk {
    Chunk::Raster(RasterChunk {
        bands: RasterBands::from_rasters(vec![band]).expect("one band"),
        ..grid
    })
}

pub struct FlowDirection {
    crs: Crs,
    region: Bbox,
    data_bounds: Option<Bbox>,
    depressions: DepressionRouting,
}

impl FlowDirection {
    pub fn new(crs: Crs, region: Bbox) -> FlowDirection {
        FlowDirection {
            crs,
            region,
            data_bounds: None,
            depressions: DepressionRouting::default(),
        }
    }

    pub fn with_depressions(mut self, depressions: DepressionRouting) -> Self {
        self.depressions = depressions;
        self
    }
}

impl Transform for FlowDirection {
    fn identity(&self) -> String {
        format!(
            "FlowDirection crs={:?} region={:?} depressions={:?}",
            self.crs, self.region, self.depressions
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Categorical)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("flow direction", &self.crs, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        Ok(Chunk::Raster(drained_flow_directions(
            out,
            input,
            self.data_bounds,
            self.depressions,
        )?))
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
pub enum FlowPartition {
    #[default]
    Single,
    Multiple,
}

pub struct FlowAccumulation {
    crs: Crs,
    region: Bbox,
    data_bounds: Option<Bbox>,
    depressions: DepressionRouting,
    partition: FlowPartition,
}

impl FlowAccumulation {
    pub fn new(crs: Crs, region: Bbox) -> FlowAccumulation {
        FlowAccumulation {
            crs,
            region,
            data_bounds: None,
            depressions: DepressionRouting::default(),
            partition: FlowPartition::Single,
        }
    }

    pub fn with_depressions(mut self, depressions: DepressionRouting) -> Self {
        self.depressions = depressions;
        self
    }

    pub fn with_partition(mut self, partition: FlowPartition) -> Self {
        self.partition = partition;
        self
    }
}

impl Transform for FlowAccumulation {
    fn identity(&self) -> String {
        format!(
            "FlowAccumulation crs={:?} region={:?} depressions={:?} partition={:?}",
            self.crs, self.region, self.depressions, self.partition
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Peak)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("flow accumulation", &self.crs, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let (grid, upstream_cells) = match self.partition {
            FlowPartition::Single => {
                let directions =
                    drained_flow_directions(out, input, self.data_bounds, self.depressions)?;
                let codes = directions.bands.band(0).expect("one band").to_raster()?;
                let upstream_cells = flow_accumulation(&codes);
                drop(codes);
                (directions, upstream_cells)
            }
            FlowPartition::Multiple => {
                let drained = drained_dem(out, input, self.data_bounds, self.depressions)?;
                let elevations = drained.bands.band(0).expect("one band").to_raster()?;
                let upstream_cells = multiple_flow_accumulation(&elevations);
                drop(elevations);
                (drained, upstream_cells)
            }
        };
        let area = contributing_area(&upstream_cells, grid.resolution);
        Ok(with_band(grid, area))
    }
}

pub struct Watershed {
    crs: Crs,
    region: Bbox,
    data_bounds: Option<Bbox>,
    depressions: DepressionRouting,
}

impl Watershed {
    pub fn new(crs: Crs, region: Bbox) -> Watershed {
        Watershed {
            crs,
            region,
            data_bounds: None,
            depressions: DepressionRouting::default(),
        }
    }

    pub fn with_depressions(mut self, depressions: DepressionRouting) -> Self {
        self.depressions = depressions;
        self
    }
}

impl Transform for Watershed {
    fn identity(&self) -> String {
        format!(
            "Watershed crs={:?} region={:?} depressions={:?}",
            self.crs, self.region, self.depressions
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Categorical)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_crs_and_region("watershed", &self.crs, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let directions = drained_flow_directions(out, input, self.data_bounds, self.depressions)?;
        let basins = watershed(&*directions.bands.band(0).expect("one band").to_raster()?);
        Ok(with_band(directions, basins))
    }
}

pub(crate) fn check_stream_threshold(element: &str, threshold: f64) -> Result<()> {
    if !(threshold.is_finite() && threshold > 0.0) {
        return Err(Error::InvalidGraph(format!(
            "{element} needs a positive threshold area, got {threshold}"
        )));
    }
    Ok(())
}

pub(crate) fn stream_orders(
    out: &WindowReq,
    input: &Chunk,
    data_bounds: Option<Bbox>,
    depressions: DepressionRouting,
    threshold: f64,
) -> Result<(RasterChunk, Raster)> {
    let directions = drained_flow_directions(out, input, data_bounds, depressions)?;
    let codes = directions.bands.band(0).expect("one band").to_raster()?;
    let area = contributing_area(&flow_accumulation(&codes), directions.resolution);
    let orders = stream_order(&area, &codes, threshold);
    Ok((directions, orders))
}

pub struct StreamOrder {
    crs: Crs,
    region: Bbox,
    threshold: f64,
    data_bounds: Option<Bbox>,
    depressions: DepressionRouting,
}

impl StreamOrder {
    pub fn new(crs: Crs, region: Bbox, threshold: f64) -> StreamOrder {
        StreamOrder {
            crs,
            region,
            threshold,
            data_bounds: None,
            depressions: DepressionRouting::default(),
        }
    }

    pub fn with_depressions(mut self, depressions: DepressionRouting) -> Self {
        self.depressions = depressions;
        self
    }
}

impl Transform for StreamOrder {
    fn identity(&self) -> String {
        format!(
            "StreamOrder crs={:?} region={:?} depressions={:?} threshold={:?}",
            self.crs, self.region, self.depressions, self.threshold
        )
    }

    fn constraint(&self) -> Constraint {
        projected_dem(&self.crs, ValueKind::Categorical)
    }

    fn configure(&mut self, _input: &Caps, area: InputArea, _output: &Caps) -> Result<()> {
        self.data_bounds = area.data_bounds;
        check_stream_threshold("stream order", self.threshold)?;
        check_crs_and_region("stream order", &self.crs, &self.region)
    }

    fn region(&self) -> Option<Bbox> {
        Some(self.region)
    }

    fn plan(&self, out: &WindowReq) -> Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> Result<Chunk> {
        let (directions, orders) = stream_orders(
            out,
            input,
            self.data_bounds,
            self.depressions,
            self.threshold,
        )?;
        Ok(with_band(directions, orders))
    }
}
