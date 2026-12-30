use std::collections::HashMap;
use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::algebra::AlgebraOp;
use geoplumb::elements::{MapAlgebra, Reproject, projected_envelope};
use geoplumb::{Bbox, Crs, Engine, Graph, NodeId, Source};
use schemars::JsonSchema;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use terrano_core::{SampleFormat, UnaryOp};

use super::base_cells::without_overviews_at;
use super::class_shapes::ClassName;
use super::cost::{OtherRead, Regridding};
use super::published::{published_op, value_kind_of_values};
use super::{OpenedRaster, PartOfSource, WorkGrid};
use crate::config::WorkAreaConfig;
use crate::{add_work_area, has_the_cells_of};

#[derive(Debug, Clone, PartialEq, Eq, Hash, Deserialize, JsonSchema)]
#[serde(transparent)]
#[schemars(extend("x-pick" = "raster"))]
pub(super) struct RasterId(#[schemars(length(min = 1, max = 64))] pub(super) String);

#[derive(Debug, Clone, Copy, Default, Serialize, Deserialize, JsonSchema)]
#[serde(rename_all = "snake_case")]
pub(super) enum HeightUnit {
    #[default]
    Metres,
    Feet,
    UsSurveyFeet,
}

impl HeightUnit {
    pub(super) fn metres(self) -> f64 {
        match self {
            HeightUnit::Metres => 1.0,
            HeightUnit::Feet => 0.3048,
            HeightUnit::UsSurveyFeet => 1200.0 / 3937.0,
        }
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct NeededRaster {
    pub id: String,
    pub value_kind: ValueKind,
}

// the rasters a request names in the settings of its op, for the caller to open
pub fn other_rasters_of_op(op: &Value) -> Result<Vec<NeededRaster>, String> {
    let entry = published_op(op)?;
    let settings = entry["properties"]
        .as_object()
        .expect("every entry has its settings");
    let mut needed = Vec::new();
    for (name, setting) in settings {
        let is_raster = |schema: &Value| schema["x-pick"] == "raster";
        let ids = match &op[name] {
            _ if !is_raster(setting) && !is_raster(&setting["items"]) => continue,
            // read_op names a missing setting
            Value::Null => continue,
            Value::Array(ids) => ids.as_slice(),
            id => std::slice::from_ref(id),
        };
        for id in ids {
            let id = id
                .as_str()
                .ok_or_else(|| format!("{name}: {id} is not the id of a raster"))?;
            needed.push(NeededRaster {
                id: id.to_string(),
                value_kind: value_kind_of_values(&setting["x-values"]),
            });
        }
    }
    Ok(needed)
}

pub struct OtherSource {
    pub source: Arc<dyn Source>,
    pub metres_per_height_unit: Option<f64>,
}

// what the caller knows of the raster of classes that an op reads
#[derive(Debug, Clone, Default)]
pub struct KnownClasses {
    pub names: Vec<ClassName>,
    // as in the settings of the op that made the map from them
    pub examples: Option<Value>,
}

pub struct OpRasters {
    pub(super) input: Arc<dyn Source>,
    pub(super) known: KnownClasses,
    others: HashMap<String, OtherSource>,
}

impl OpRasters {
    // others by the id a request names them with
    pub fn new(input: Arc<dyn Source>, others: HashMap<String, OtherSource>) -> OpRasters {
        OpRasters {
            input,
            known: KnownClasses::default(),
            others,
        }
    }

    pub fn with_known_classes(self, known: KnownClasses) -> OpRasters {
        OpRasters { known, ..self }
    }
}

impl From<Arc<dyn Source>> for OpRasters {
    fn from(input: Arc<dyn Source>) -> OpRasters {
        OpRasters::new(input, HashMap::new())
    }
}

pub(super) struct OtherRaster {
    pub(super) raster: OpenedRaster,
    metres_per_height_unit: Option<f64>,
}

pub(super) struct OtherRasters {
    by_id: HashMap<RasterId, OtherRaster>,
}

impl OtherRasters {
    pub(super) fn open(op: &Value, rasters: OpRasters) -> Result<OtherRasters, String> {
        let mut sources = rasters.others;
        let mut by_id = HashMap::new();
        for NeededRaster { id, value_kind } in other_rasters_of_op(op)? {
            let Some(other) = sources.remove(&id) else {
                if by_id.contains_key(&RasterId(id.clone())) {
                    continue;
                }
                return Err(format!("the raster {id} was not opened"));
            };
            let raster = OpenedRaster::new(other.source)?;
            let opened_as = raster.value_kinds.band(0);
            if opened_as != value_kind {
                return Err(format!(
                    "the op reads {value_kind:?} values of the raster {id}, which was opened as {opened_as:?}"
                ));
            }
            by_id.insert(
                RasterId(id),
                OtherRaster {
                    raster,
                    metres_per_height_unit: other.metres_per_height_unit,
                },
            );
        }
        Ok(OtherRasters { by_id })
    }

    pub(super) fn get(&self, id: &RasterId) -> &OtherRaster {
        &self.by_id[id]
    }
}

fn projected(from: &Crs, to: &Crs, area: &Bbox) -> Result<Bbox, String> {
    match from == to {
        true => Ok(*area),
        false => projected_envelope(from, to, area).map_err(|e| e.to_string()),
    }
}

// in the crs of the first raster
pub(super) fn shared_extent(raster: &OpenedRaster, other: &OpenedRaster) -> Result<Bbox, String> {
    let shared = if raster.crs == other.crs {
        raster.extent.intersection(&other.extent)
    } else {
        let degrees = Crs::wgs84();
        let of_raster = projected(&raster.crs, &degrees, &raster.extent)?;
        let of_other = projected(&other.crs, &degrees, &other.extent)?;
        match of_raster.intersection(&of_other) {
            Some(shared) => projected(&degrees, &raster.crs, &shared)?.intersection(&raster.extent),
            None => None,
        }
    };
    shared.ok_or_else(|| "the rasters do not cover any common ground".to_string())
}

impl OtherRaster {
    // utm has no place for a raster of the whole earth
    fn near(&self, work: &WorkGrid) -> Result<Option<Arc<dyn Source>>, String> {
        const MARGIN_CELLS: f64 = 4.0;
        let raster = &self.raster;
        let area = projected(&work.crs, &raster.crs, &work.grid.bbox())?;
        if area.intersection(&raster.extent).is_none() {
            return Ok(None);
        }
        if raster.crs == work.crs {
            return Ok(Some(Arc::clone(&raster.source)));
        }
        let margin =
            area.width().max(area.height()) + MARGIN_CELLS * raster.source.grid().base_resolution;
        let part = area
            .expand(margin)
            .intersection(&raster.extent)
            .expect("the raster reaches the area without the margin");
        Ok(Some(Arc::new(PartOfSource {
            source: Arc::clone(&raster.source),
            extent: part,
            data_bounds: part,
        })))
    }

    // none when it has no cell in the area
    fn on_grid(&self, work: &WorkGrid) -> Result<Option<PreparedOther>, String> {
        let Some(source) = self.near(work)? else {
            return Ok(None);
        };
        let area = work.grid.bbox();
        let covered = projected(
            &self.raster.crs,
            &work.crs,
            &source.extent().unwrap_or(area),
        )
        .ok()
        .and_then(|extent| extent.intersection(&area))
        .unwrap_or(area);
        let share_of_grid = covered.width() * covered.height() / (area.width() * area.height());
        let is_regridded = !has_the_cells_of(&work.work_area(), source.as_ref(), &self.raster.crs);
        let cell_size = match self.raster.crs == work.crs {
            true => source.grid().base_resolution,
            false => {
                let mut graph = Graph::new();
                let node = graph.add_shared_source(Arc::clone(&source));
                let node = graph.add_transform(node, Box::new(Reproject::new(work.crs.clone())));
                let warped = Engine::new(graph, 0).map_err(|e| e.to_string())?;
                warped.grid(node).base_resolution
            }
        };
        Ok(Some(PreparedOther {
            source,
            regridding: match is_regridded {
                true => Regridding::onto(&work.crs, &self.raster.crs),
                false => Regridding::None,
            },
            raster_cell_size: cell_size,
            share_of_grid,
            formats: self.raster.formats(),
            crs: self.raster.crs.clone(),
            is_regridded,
            metres_per_height_unit: self.metres_per_height_unit,
        }))
    }
}

pub(super) struct PreparedOther {
    source: Arc<dyn Source>,
    regridding: Regridding,
    // in the crs of the result
    raster_cell_size: f64,
    share_of_grid: f64,
    // of each band
    pub(super) formats: Vec<SampleFormat>,
    crs: Crs,
    is_regridded: bool,
    metres_per_height_unit: Option<f64>,
}

impl PreparedOther {
    // in units of the result's crs
    fn source_at(&self, cell_size: f64) -> Arc<dyn Source> {
        let in_own_units = cell_size / self.raster_cell_size * self.source.grid().base_resolution;
        without_overviews_at(Arc::clone(&self.source), in_own_units)
    }

    fn read_at(&self, cell_size: f64) -> OtherRead {
        OtherRead {
            source: self.source_at(cell_size),
            bands: self.formats.len() as u16,
            regridding: self.regridding,
            raster_cell_size: self.raster_cell_size,
            share_of_grid: self.share_of_grid,
        }
    }

    pub(super) fn on_the_cells(&self) -> Option<Arc<dyn Source>> {
        (!self.is_regridded).then(|| Arc::clone(&self.source))
    }

    pub(super) fn add_to(&self, graph: &mut Graph, work_area: &WorkAreaConfig) -> NodeId {
        let node = graph.add_shared_source(self.source_at(work_area.resolution));
        match self.is_regridded {
            true => add_work_area(graph, node, work_area),
            false => node,
        }
    }

    // not resampled onto the cells of the result
    pub(super) fn add_own_cells_to(&self, graph: &mut Graph, crs: &Crs) -> NodeId {
        let node = graph.add_shared_source(Arc::clone(&self.source));
        match self.crs == *crs {
            true => node,
            false => graph.add_transform(node, Box::new(Reproject::new(crs.clone()))),
        }
    }

    pub(super) fn add_heights_to(
        &self,
        graph: &mut Graph,
        work_area: &WorkAreaConfig,
        unit: Option<HeightUnit>,
    ) -> NodeId {
        let node = self.add_to(graph, work_area);
        self.in_metres(graph, node, unit)
    }

    pub(super) fn in_metres(
        &self,
        graph: &mut Graph,
        node: NodeId,
        unit: Option<HeightUnit>,
    ) -> NodeId {
        match unit.map(HeightUnit::metres).or(self.metres_per_height_unit) {
            Some(metres) if metres != 1.0 => {
                let in_metres = AlgebraOp::Unary(UnaryOp::Multiply(metres));
                graph.add_transform(node, Box::new(MapAlgebra::new(in_metres)))
            }
            _ => node,
        }
    }
}

pub(super) struct PreparedOthers {
    by_id: HashMap<RasterId, PreparedOther>,
}

impl PreparedOthers {
    pub(super) fn new(others: &OtherRasters, work: &WorkGrid) -> Result<PreparedOthers, String> {
        let by_id = others
            .by_id
            .iter()
            .filter_map(|(id, other)| {
                let prepared = other.on_grid(work).transpose()?;
                Some(prepared.map(|prepared| (id.clone(), prepared)))
            })
            .collect::<Result<_, String>>()?;
        Ok(PreparedOthers { by_id })
    }

    pub(super) fn get(&self, id: &RasterId) -> Result<&PreparedOther, String> {
        let RasterId(name) = id;
        self.by_id
            .get(id)
            .ok_or_else(|| format!("the raster {name} does not reach the area"))
    }

    pub(super) fn reads_at(&self, cell_size: f64) -> Vec<OtherRead> {
        let others = self.by_id.values();
        others.map(|other| other.read_at(cell_size)).collect()
    }
}

// a raster of another band count has no partner for some bands
pub(super) fn check_bands(raster: &OpenedRaster, other: &OtherRaster) -> Result<(), String> {
    let (bands, of_other) = (raster.bands, other.raster.bands);
    if bands != of_other {
        return Err(format!(
            "the first raster has {bands} bands and the other one {of_other}, and each band needs its partner: pick one band of each with bandmath, such as b0"
        ));
    }
    Ok(())
}
