use std::path::Path;

use geoplumb::elements::sieve::Connectedness;
use geoplumb::elements::{BandMath, MOST_OUTLINE_POINTS, Polygonize, Sieve};
use geoplumb::export::ExportGrid;
use geoplumb::two_groups::{SplitCells, at_threshold, split_at_the_gap, split_water_from_land};
use geoplumb::{Crs, Engine, Error, Graph, NodeId, VectorFeature};
use schemars::JsonSchema;
use serde::Deserialize;
use serde_json::json;
use topoi_core::MultiPolygon;
use topoi_core::geojson::FeatureGeometry;

use super::features::{check_outlines, features_of, in_lonlat};
use super::report::ReportValue;
use super::summary::{RasterOpSummary, for_each_value, square_metres_of_a_cell_by_row};
use super::{CACHE_BYTES, PreparedRaster, RasterOpResult, SolvedChain, write_layer, write_raster};

#[derive(Debug, Clone, Deserialize, JsonSchema)]
#[serde(deny_unknown_fields)]
pub(super) struct WaterSettings {
    #[serde(default)]
    #[schemars(
        with = "u16",
        title = "Green band of an image, 0 for the first, empty for an index",
        range(min = 0, max = 1000)
    )]
    green_band: Option<u16>,
    #[serde(default)]
    #[schemars(
        with = "u16",
        title = "Near infrared band of an image, or shortwave infrared for brown water, 0 for the first, empty for an index",
        range(min = 0, max = 1000)
    )]
    infrared_band: Option<u16>,
    #[serde(default)]
    #[schemars(
        with = "f64",
        title = "Lowest index of water, found from the image when empty",
        range(min = -1.0, max = 1.0)
    )]
    lowest_index: Option<f64>,
    #[serde(default = "default_smallest_area")]
    #[schemars(title = "Smallest area, a smaller one takes the class around it", range(min = 0.0, max = 100000000.0), extend("x-unit" = "m²"))]
    smallest_area: f64,
}

fn default_smallest_area() -> f64 {
    // 10 cells of sentinel-2
    1000.0
}

impl WaterSettings {
    pub(super) fn removes_specks(&self) -> bool {
        self.smallest_area > 0.0
    }

    fn index_formula(&self) -> Result<Option<String>, String> {
        // McFeeters 1996 with near infrared, Xu 2006 with shortwave infrared
        match (self.green_band, self.infrared_band) {
            (None, None) => Ok(None),
            (Some(green), Some(infrared)) if green != infrared => Ok(Some(format!(
                "(b{green} - b{infrared}) / (b{green} + b{infrared})"
            ))),
            (Some(_), Some(_)) => Err("the green and the infrared band are the same one".into()),
            _ => Err("an image needs both its green band and its infrared band".into()),
        }
    }
}

#[derive(Debug)]
pub(super) enum ThresholdOp {
    WaterMap(WaterSettings),
    WaterAreas(WaterSettings),
    LowAndHigh,
}

impl ThresholdOp {
    fn water(&self) -> Option<&WaterSettings> {
        match self {
            ThresholdOp::WaterMap(settings) | ThresholdOp::WaterAreas(settings) => Some(settings),
            ThresholdOp::LowAndHigh => None,
        }
    }

    pub(super) fn result(&self) -> RasterOpResult {
        match self {
            ThresholdOp::WaterMap(_) | ThresholdOp::LowAndHigh => RasterOpResult::Raster {
                is_categorical: true,
                bands: 1,
            },
            ThresholdOp::WaterAreas(_) => RasterOpResult::Features,
        }
    }

    pub(super) fn check_bands(&self, raster_bands: u16) -> Result<(), String> {
        let Some(settings) = self.water() else {
            return Ok(());
        };
        if settings.index_formula()?.is_none() && raster_bands != 1 {
            return Err(format!(
                "a water index is one band, and this raster has {raster_bands}: set the green and the infrared band of an image"
            ));
        }
        let bands = [settings.green_band, settings.infrared_band];
        match bands.into_iter().flatten().max() {
            Some(last) if last >= raster_bands => Err(format!(
                "there is no band b{last}, and the last band of the raster is b{}",
                raster_bands - 1
            )),
            _ => Ok(()),
        }
    }
}

pub(super) struct ThresholdRun<'a> {
    pub(super) prepared: &'a PreparedRaster,
    pub(super) crs: &'a Crs,
    pub(super) grid: ExportGrid,
    pub(super) kind: &'a str,
    pub(super) output: &'a Path,
}

impl ThresholdRun<'_> {
    pub(super) async fn write(&self, op: &ThresholdOp) -> Result<RasterOpSummary, String> {
        let threshold = match op.water().and_then(|settings| settings.lowest_index) {
            Some(lowest_index) => Threshold::Set(lowest_index),
            None => Threshold::Found(self.found_split(op).await?),
        };
        match op {
            ThresholdOp::WaterMap(settings) => {
                let chain = self.water(settings, &threshold)?;
                let areas = self.write_areas(chain).await?;
                Ok(report_of_water_map(&areas, &threshold))
            }
            ThresholdOp::WaterAreas(settings) => {
                let features = self.water_areas(settings, &threshold).await?;
                let report = report_of_water_areas(&features, &threshold);
                write_layer(
                    self.output,
                    self.kind,
                    in_lonlat(
                        features.into_iter().map(|area| area.feature).collect(),
                        self.crs,
                    )?,
                )?;
                Ok(report)
            }
            ThresholdOp::LowAndHigh => {
                let mut graph = Graph::new();
                let node = self.prepared.add_to(&mut graph, None)?;
                let node = graph.add_transform(node, Box::new(at_threshold(threshold.value())));
                let chain = solved(graph, node, CACHE_BYTES)?;
                let areas = self.write_areas(chain).await?;
                Ok(report_of_low_and_high(&areas, &threshold))
            }
        }
    }

    fn add_index_to(
        &self,
        graph: &mut Graph,
        op: Option<&WaterSettings>,
    ) -> Result<NodeId, String> {
        let node = self.prepared.add_to(graph, None)?;
        let formula = op.map(WaterSettings::index_formula).transpose()?.flatten();
        Ok(match formula {
            None => node,
            Some(formula) => {
                let index = BandMath::new(&formula).map_err(|e| e.to_string())?;
                graph.add_transform(node, Box::new(index))
            }
        })
    }

    async fn found_split(&self, op: &ThresholdOp) -> Result<SplitCells, String> {
        let mut graph = Graph::new();
        let node = self.add_index_to(&mut graph, op.water())?;
        let SolvedChain { engine, node } = solved(graph, node, CACHE_BYTES)?;
        let area = self.grid.bbox();
        let split = match op {
            ThresholdOp::LowAndHigh => split_at_the_gap(&engine, node, area).await,
            _ => split_water_from_land(&engine, node, area).await,
        };
        split.map_err(|error| match error {
            Error::Threshold(reason) => reason,
            other => other.to_string(),
        })
    }

    fn add_water_to(
        &self,
        graph: &mut Graph,
        settings: &WaterSettings,
        threshold: &Threshold,
    ) -> Result<NodeId, String> {
        let index = self.add_index_to(graph, Some(settings))?;
        let water = graph.add_transform(index, Box::new(at_threshold(threshold.value())));
        if !settings.removes_specks() {
            return Ok(water);
        }
        // polygons join cells at their sides alone
        let sieve = Sieve::with_smallest_area(
            settings.smallest_area,
            Connectedness::Four,
            Some(self.grid.bbox()),
        );
        Ok(graph.add_transform(water, Box::new(sieve)))
    }

    fn cache_bytes(&self, settings: &WaterSettings) -> usize {
        if !settings.removes_specks() {
            return CACHE_BYTES;
        }
        let cells = (self.grid.cols + 1) as f64 * (self.grid.rows + 1) as f64;
        CACHE_BYTES.max(Engine::region_bytes(cells, 1).ceil() as usize)
    }

    fn water(
        &self,
        settings: &WaterSettings,
        threshold: &Threshold,
    ) -> Result<SolvedChain, String> {
        let mut graph = Graph::new();
        let node = self.add_water_to(&mut graph, settings, threshold)?;
        solved(graph, node, self.cache_bytes(settings))
    }

    async fn write_areas(&self, chain: SolvedChain) -> Result<ClassAreas, String> {
        let written = write_raster(chain, self.grid, self.output).await?;
        let square_metres = square_metres_of_a_cell_by_row(self.crs, &self.grid)?;
        let mut areas = ClassAreas {
            low: 0.0,
            high: 0.0,
        };
        for_each_value(written, |_, row, value| match value == 1.0 {
            true => areas.high += square_metres[row],
            false => areas.low += square_metres[row],
        })
        .map_err(|e| e.to_string())?;
        Ok(areas)
    }

    async fn water_areas(
        &self,
        settings: &WaterSettings,
        threshold: &Threshold,
    ) -> Result<Vec<WaterArea>, String> {
        let mut graph = Graph::new();
        let water = self.add_water_to(&mut graph, settings, threshold)?;
        let outlines = graph.add_transform(water, Box::new(Polygonize::default()));
        let engine = Engine::new(graph, self.cache_bytes(settings)).map_err(|e| e.to_string())?;
        check_outlines(
            &engine,
            water,
            &self.grid,
            MOST_OUTLINE_POINTS,
            "set a larger smallest area",
        )
        .await?;
        let classes = features_of(&engine, outlines, &self.grid).await?;
        let is_water = |class: &&VectorFeature| class.properties["value"] == 1;
        let water = match classes.iter().find(is_water).map(|class| &class.geometry) {
            Some(FeatureGeometry::MultiPolygon(water)) => water.polygons(),
            // dissolve joins the pieces of one lake into a Polygon
            Some(FeatureGeometry::Polygon(water)) => std::slice::from_ref(water),
            _ => return Err("no water is as large as the smallest area".into()),
        };
        let mut polygons: Vec<_> = (water.iter())
            .map(|polygon| (polygon.area(), polygon))
            .collect();
        polygons.sort_by(|a, b| b.0.total_cmp(&a.0));
        Ok(polygons
            .into_iter()
            .enumerate()
            .map(|(index, (square_metres, polygon))| WaterArea {
                square_metres,
                feature: VectorFeature {
                    id: index as u64 + 1,
                    geometry: FeatureGeometry::MultiPolygon(MultiPolygon::new(vec![
                        polygon.clone(),
                    ])),
                    properties: [("square_metres".to_string(), json!(square_metres))].into(),
                },
            })
            .collect())
    }
}

fn solved(graph: Graph, node: NodeId, cache_bytes: usize) -> Result<SolvedChain, String> {
    let engine = Engine::new(graph, cache_bytes).map_err(|e| e.to_string())?;
    Ok(SolvedChain { engine, node })
}

enum Threshold {
    Set(f64),
    Found(SplitCells),
}

impl Threshold {
    fn value(&self) -> f64 {
        match self {
            Threshold::Set(threshold) => *threshold,
            Threshold::Found(split) => split.threshold,
        }
    }

    fn values(&self, name: &str) -> Vec<ReportValue> {
        let mut values = vec![ReportValue::new(name, self.value(), "")];
        if let Threshold::Found(split) = self {
            values.push(ReportValue::new(
                "How clearly the two groups differ, 1 at most",
                split.separability,
                "",
            ));
            if let Some(second) = split.second_threshold {
                values.push(ReportValue::new(
                    "Second limit in the wet cells",
                    second,
                    "",
                ));
            }
        }
        values
    }
}

struct ClassAreas {
    low: f64,
    high: f64,
}

struct WaterArea {
    square_metres: f64,
    feature: VectorFeature,
}

fn notes_on_water(threshold: &Threshold, is_mostly_water: bool) -> Vec<&'static str> {
    let mut notes = vec![
        "Snow, ice, cloud and deep shadow can have the index of water. Compare the result with the image.",
    ];
    if is_mostly_water {
        notes.push(
            "More than half of the area is marked as water. Unless it is mostly sea or lake, that is snow or cloud.",
        );
    }
    if let Threshold::Found(SplitCells {
        second_threshold: Some(_),
        ..
    }) = threshold
    {
        notes.push(
            "The wet cells form two groups themselves. The lower one can be snow, ice or shadow, or shallow and muddy water. Set the second limit as the lowest index of water to leave it out.",
        );
    }
    notes
}

const LOWEST_INDEX: &str = "Lowest index of water";

fn report_of_water_map(areas: &ClassAreas, threshold: &Threshold) -> RasterOpSummary {
    let ClassAreas { low, high } = areas;
    let mut values = vec![
        ReportValue::new("Water", *high, "m²"),
        ReportValue::new("Land", *low, "m²"),
        ReportValue::new("Share of water", 100.0 * high / (low + high), "%"),
    ];
    values.extend(threshold.values(LOWEST_INDEX));
    RasterOpSummary::Report {
        values,
        notes: notes_on_water(threshold, high > low),
        shown: None,
    }
}

fn report_of_water_areas(areas: &[WaterArea], threshold: &Threshold) -> RasterOpSummary {
    let square_metres = areas.iter().map(|area| area.square_metres);
    let mut values = vec![
        ReportValue::new("Water areas", areas.len() as f64, ""),
        ReportValue::new("Water", square_metres.clone().sum(), "m²"),
        ReportValue::new("Largest area", square_metres.fold(0.0, f64::max), "m²"),
    ];
    values.extend(threshold.values(LOWEST_INDEX));
    let is_mostly_water =
        matches!(threshold, Threshold::Found(split) if split.high.cells > split.low.cells);
    RasterOpSummary::Report {
        values,
        notes: notes_on_water(threshold, is_mostly_water),
        shown: None,
    }
}

fn report_of_low_and_high(areas: &ClassAreas, threshold: &Threshold) -> RasterOpSummary {
    let mut values = threshold.values("Lowest value of the high group");
    values.push(ReportValue::new("Low group", areas.low, "m²"));
    values.push(ReportValue::new("High group", areas.high, "m²"));
    RasterOpSummary::Report {
        values,
        notes: Vec::new(),
        shown: None,
    }
}
