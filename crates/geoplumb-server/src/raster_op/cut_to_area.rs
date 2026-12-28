use geoplumb::caps::Constraint;
use geoplumb::element::Transform;
use geoplumb::window::GridSpec;
use geoplumb::{Bbox, CapsSet, Chunk, WindowReq};

// ends the raster at the area an op computes, as a file cut to it does
pub(super) struct CutToArea {
    pub(super) area: Bbox,
}

impl Transform for CutToArea {
    fn constraint(&self) -> Constraint {
        Constraint::Identity(CapsSet::any_raster())
    }

    fn identity(&self) -> String {
        format!("CutToArea {:?}", self.area)
    }

    fn output_grid(
        &self,
        input: &GridSpec,
        _input_extent: Option<Bbox>,
    ) -> geoplumb::Result<(GridSpec, Option<Bbox>)> {
        Ok((*input, Some(self.area)))
    }

    fn plan(&self, out: &WindowReq) -> geoplumb::Result<WindowReq> {
        Ok(*out)
    }

    fn compute(&self, out: &WindowReq, input: &Chunk) -> geoplumb::Result<Chunk> {
        Ok(Chunk::Raster(input.raster()?.crop_to(&out.bbox)))
    }
}
