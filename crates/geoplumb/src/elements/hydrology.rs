use crate::bands::RasterBands;
use crate::caps::{
    BandKinds, Caps, CapsPattern, CapsSet, Constraint, Crs, Dtype, RasterPattern, SetField,
    ValueKind,
};
use crate::chunk::{Chunk, RasterChunk};
use crate::element::{InputArea, Transform};
use crate::error::{Error, Result};
use crate::window::{Bbox, WindowReq};
use terrano_core::{
    Raster, fill_sinks, flow_accumulation, flow_direction, stream_order, watershed,
};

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

fn filled_flow_directions(
    out: &WindowReq,
    input: &Chunk,
    data_bounds: Option<Bbox>,
) -> Result<RasterChunk> {
    // fill_sinks seeds its flood at the raster edge
    let dem = input.raster()?.crop_to(&out.bbox);
    let directions = flow_direction(&fill_sinks(&*dem.band_within(0, data_bounds)?));
    Ok(RasterChunk {
        bands: RasterBands::from_rasters(vec![directions]).expect("one band"),
        ..dem
    })
}

fn contributing_area(directions: &Raster, resolution: f64) -> Raster {
    let cell_area = resolution * resolution;
    // terrano's flow_accumulation counts upstream cells without the cell itself
    let upstream_cells = flow_accumulation(directions);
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
}

impl FlowDirection {
    pub fn new(crs: Crs, region: Bbox) -> FlowDirection {
        FlowDirection {
            crs,
            region,
            data_bounds: None,
        }
    }
}

impl Transform for FlowDirection {
    fn identity(&self) -> String {
        format!("FlowDirection crs={:?} region={:?}", self.crs, self.region)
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
        Ok(Chunk::Raster(filled_flow_directions(
            out,
            input,
            self.data_bounds,
        )?))
    }
}

pub struct FlowAccumulation {
    crs: Crs,
    region: Bbox,
    data_bounds: Option<Bbox>,
}

impl FlowAccumulation {
    pub fn new(crs: Crs, region: Bbox) -> FlowAccumulation {
        FlowAccumulation {
            crs,
            region,
            data_bounds: None,
        }
    }
}

impl Transform for FlowAccumulation {
    fn identity(&self) -> String {
        format!(
            "FlowAccumulation crs={:?} region={:?}",
            self.crs, self.region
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
        let directions = filled_flow_directions(out, input, self.data_bounds)?;
        let codes = directions.bands.band(0).expect("one band").to_raster()?;
        let area = contributing_area(&codes, directions.resolution);
        Ok(with_band(directions, area))
    }
}

pub struct Watershed {
    crs: Crs,
    region: Bbox,
    data_bounds: Option<Bbox>,
}

impl Watershed {
    pub fn new(crs: Crs, region: Bbox) -> Watershed {
        Watershed {
            crs,
            region,
            data_bounds: None,
        }
    }
}

impl Transform for Watershed {
    fn identity(&self) -> String {
        format!("Watershed crs={:?} region={:?}", self.crs, self.region)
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
        let directions = filled_flow_directions(out, input, self.data_bounds)?;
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
    threshold: f64,
) -> Result<(RasterChunk, Raster)> {
    let directions = filled_flow_directions(out, input, data_bounds)?;
    let codes = directions.bands.band(0).expect("one band").to_raster()?;
    let area = contributing_area(&codes, directions.resolution);
    let orders = stream_order(&area, &codes, threshold);
    Ok((directions, orders))
}

pub struct StreamOrder {
    crs: Crs,
    region: Bbox,
    threshold: f64,
    data_bounds: Option<Bbox>,
}

impl StreamOrder {
    pub fn new(crs: Crs, region: Bbox, threshold: f64) -> StreamOrder {
        StreamOrder {
            crs,
            region,
            threshold,
            data_bounds: None,
        }
    }
}

impl Transform for StreamOrder {
    fn identity(&self) -> String {
        format!(
            "StreamOrder crs={:?} region={:?} threshold={:?}",
            self.crs, self.region, self.threshold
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
        let (directions, orders) = stream_orders(out, input, self.data_bounds, self.threshold)?;
        Ok(with_band(directions, orders))
    }
}
