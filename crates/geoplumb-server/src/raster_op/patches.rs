use std::collections::{BTreeMap, HashSet};

use geoplumb::elements::{MeasuredPatches, PatchGrid, PatchSettings};
use geoplumb::export::ExportGrid;
use geoplumb::window::WindowReq;
use geoplumb::{Chunk, Crs, VectorFeature};
use terrano_core::{ClassDiversity, Patch, PatchStatistics, Raster};

use super::SolvedChain;
use super::features::strips;
use super::report::ReportValue;
use super::summary::RasterOpSummary;

const MOST_CLASSES: usize = 256;
const SQUARE_METRES_PER_HECTARE: f64 = 1e4;
const SQUARE_METRES_PER_SQUARE_KILOMETRE: f64 = 1e6;

const SMALL_PATCHES_LEFT_OUT: &str =
    "Patches under the smallest size for the map are in these numbers and not on the map.";
const OUTLINES_LEFT_OUT: &str = "The patches are not on the map, because their outlines have too many corners to draw. The numbers here are of all patches. A smaller area or larger cells fit on the map. If the area is only slightly too large, a larger smallest patch helps too.";

pub(super) struct ReportedPatches {
    pub(super) features: Vec<VectorFeature>,
    pub(super) report: RasterOpSummary,
}

pub(super) async fn reported_patches(
    raster: SolvedChain,
    crs: &Crs,
    grid: &ExportGrid,
    settings: PatchSettings,
    name: impl Fn(f64) -> Option<String>,
) -> Result<ReportedPatches, String> {
    let classes = whole_raster(raster, grid).await?;
    let patch_grid = PatchGrid {
        window: WindowReq {
            bbox: grid.bbox(),
            resolution: grid.pixel_size,
            time: None,
        },
        crs: crs.clone(),
    };
    let measured = tokio::task::spawn_blocking(move || settings.measure(classes, &patch_grid));
    let MeasuredPatches { patches, features } = measured
        .await
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())?;
    if patches.is_empty() {
        return Err("no cell of the area has a class".to_string());
    }
    let not_on_the_map = match &features {
        None => Some(OUTLINES_LEFT_OUT),
        Some(features) if features.is_empty() => {
            return Err(format!(
                "every patch is smaller than {} m², the smallest patch for the map: choose a smaller one",
                settings.smallest_drawn_square_metres
            ));
        }
        Some(features) if features.len() < patches.len() => Some(SMALL_PATCHES_LEFT_OUT),
        Some(_) => None,
    };
    let cell_metres = grid.pixel_size * crs.metres_per_unit().map_err(|e| e.to_string())?;
    let report = report_of_patches(&patches, not_on_the_map, cell_metres, name);
    Ok(ReportedPatches {
        features: features.unwrap_or_default(),
        report,
    })
}

async fn whole_raster(raster: SolvedChain, grid: &ExportGrid) -> Result<Raster, String> {
    let SolvedChain { engine, node } = raster;
    let mut cells = Vec::with_capacity(grid.cols * grid.rows);
    let mut classes = HashSet::new();
    for strip in strips(grid) {
        let pulled = engine.pull(node, strip).await.and_then(Chunk::into_raster);
        let pulled = pulled.map_err(|e| e.to_string())?.crop_to(&strip.bbox);
        let band = pulled.bands.band(0).expect("the op reads one band");
        let band = band.to_raster().map_err(|e| e.to_string())?;
        for &value in band.data() {
            if band.is_nodata(value) {
                cells.push(f64::NAN);
                continue;
            }
            // most cells have the class of the cell before
            if cells.last() != Some(&value) && classes.insert(value.to_bits()) {
                if value.fract() != 0.0 {
                    return Err(format!(
                        "the raster has the value {value}, and classes are whole numbers"
                    ));
                }
                if classes.len() > MOST_CLASSES {
                    return Err(format!(
                        "the raster has more than {MOST_CLASSES} classes, which is the most: make fewer with reclassify"
                    ));
                }
            }
            cells.push(value);
        }
    }
    Raster::from_vec(grid.cols, grid.rows, cells, grid.pixel_size, f64::NAN)
        .map_err(|e| e.to_string())
}

fn report_of_patches(
    patches: &[Patch],
    not_on_the_map: Option<&'static str>,
    cell_metres: f64,
    name: impl Fn(f64) -> Option<String>,
) -> RasterOpSummary {
    let mut by_class: BTreeMap<i64, Vec<&Patch>> = BTreeMap::new();
    for patch in patches {
        by_class.entry(patch.value as i64).or_default().push(patch);
    }
    let map = PatchStatistics::of(patches.iter()).expect("the map has patches");
    let cells_of_classes = by_class
        .values()
        .map(|of_class| of_class.iter().map(|patch| patch.cells).sum());
    let diversity = ClassDiversity::of(cells_of_classes);
    let ground = MapGround {
        square_metres: map.cells as f64 * cell_metres.powi(2),
        cell_metres,
    };

    let mut values = vec![
        ReportValue::new("Area with a class", ground.square_metres, "m²"),
        ReportValue::new("Classes", diversity.classes as f64, ""),
        ReportValue::new("Shannon diversity", diversity.shannon, ""),
        ReportValue::new("Simpson diversity", diversity.simpson, ""),
        ReportValue::new("Pielou evenness", diversity.pielou_evenness, ""),
    ];
    // a side between two patches is one edge of the map
    let edge_sides = map.sides_at_other_patches as f64 / 2.0;
    ground.add_rows("Whole map", &map, edge_sides, &mut values);
    for (class, of_class) in &by_class {
        let statistics =
            PatchStatistics::of(of_class.iter().copied()).expect("the class has patches");
        let title = name(*class as f64).unwrap_or_else(|| format!("Class {class}"));
        let square_metres = statistics.cells as f64 * cell_metres.powi(2);
        let share = 100.0 * square_metres / ground.square_metres;
        values.push(ReportValue::new(
            format!("{title}: area"),
            square_metres,
            "m²",
        ));
        values.push(ReportValue::new(
            format!("{title}: share of the map"),
            share,
            "%",
        ));
        let edge_sides = statistics.sides_at_other_patches as f64;
        ground.add_rows(&title, &statistics, edge_sides, &mut values);
    }
    let always = [
        "An edge lies between two classes. The border of the area and of cells without a value is no edge, but it counts in the outline and the shape of a patch.",
        "A shape of 1 is a square, and a larger number is a longer or more ragged patch.",
        "The distance goes from the middle of the closest cell of a patch to that of the nearest patch of its class. Patches at the border of the area are cut off there, and one outside can be nearer.",
    ];
    let notes = not_on_the_map.into_iter().chain(always).collect();
    RasterOpSummary::report(values, notes)
}

struct MapGround {
    square_metres: f64,
    cell_metres: f64,
}

impl MapGround {
    fn add_rows(
        &self,
        title: &str,
        statistics: &PatchStatistics,
        edge_sides: f64,
        values: &mut Vec<ReportValue>,
    ) {
        let cell_square_metres = self.cell_metres.powi(2);
        let patches = statistics.patches as f64;
        let edge_metres = edge_sides * self.cell_metres;
        let per = |amount: f64, square_metres: f64| amount / self.square_metres * square_metres;
        let largest = statistics.largest_cells as f64 * cell_square_metres;
        let mut add = |measure: &str, value: f64, unit: &'static str| {
            values.push(ReportValue::new(format!("{title}: {measure}"), value, unit));
        };
        add("patches", patches, "");
        add(
            "patches per km²",
            per(patches, SQUARE_METRES_PER_SQUARE_KILOMETRE),
            "",
        );
        add("largest patch, share of the map", per(largest, 100.0), "%");
        add(
            "mean patch size",
            statistics.mean_cells * cell_square_metres,
            "m²",
        );
        add(
            "standard deviation of patch size",
            statistics.standard_deviation_cells * cell_square_metres,
            "m²",
        );
        add("mean shape", statistics.mean_shape_index, "");
        add(
            "mean shape weighted by area",
            statistics.mean_shape_index_by_area,
            "",
        );
        add("length of edges", edge_metres, "m");
        add(
            "edges per hectare",
            per(edge_metres, SQUARE_METRES_PER_HECTARE),
            "m",
        );
        if let Some(cells) = statistics.mean_cells_to_nearest {
            add(
                "mean distance to the nearest patch of the class",
                cells * self.cell_metres,
                "m",
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use geoplumb::caps::ValueKind;
    use geoplumb::elements::{Connectedness, RasterSrc};
    use geoplumb::{Engine, Graph};
    use terrano_core::BandedRaster;

    use super::*;

    const GRID: ExportGrid = ExportGrid {
        origin_x: 400_000.0,
        origin_y: 5_200_000.0,
        pixel_size: 10.0,
        cols: 6,
        rows: 5,
    };

    async fn reported(most_points: f64) -> ReportedPatches {
        // a frame around a field, whose 4 corners are those of the frame's hole
        let is_field =
            |column: usize, row: usize| (1..5).contains(&column) && (1..4).contains(&row);
        let cells = (0..GRID.cols * GRID.rows).map(|index| {
            match is_field(index % GRID.cols, index / GRID.cols) {
                true => 2.0,
                false => 1.0,
            }
        });
        let cells = Raster::from_vec(GRID.cols, GRID.rows, cells.collect(), 10.0, f64::NAN);
        let bands = BandedRaster::new(vec![cells.unwrap()]).unwrap();
        let crs = Crs::from_epsg(32632).unwrap();
        let source = RasterSrc::new(
            bands,
            GRID.origin_x,
            GRID.origin_y,
            crs.clone(),
            ValueKind::Categorical,
        );
        let mut graph = Graph::new();
        let node = graph.add_source(Box::new(source));
        let raster = SolvedChain {
            engine: Engine::new(graph, 1 << 20).unwrap(),
            node,
        };
        let settings = PatchSettings {
            connectedness: Connectedness::Four,
            smallest_drawn_square_metres: 0.0,
            most_points,
        };
        let reported = reported_patches(raster, &crs, &GRID, settings, |_| None).await;
        reported.unwrap()
    }

    #[tokio::test]
    async fn a_map_over_the_most_points_has_its_report_and_says_that_it_has_no_outlines() {
        let (drawn, not_drawn) = (reported(4.0).await, reported(3.0).await);
        assert_eq!((drawn.features.len(), not_drawn.features.len()), (2, 0));
        let [(values, notes), (values_only, notes_only)] =
            [drawn.report, not_drawn.report].map(|report| match report {
                RasterOpSummary::Report { values, notes, .. } => (values, notes),
                other => panic!("{other:?}"),
            });
        assert!(values.iter().any(|row| row.name == "Class 2: patches"));
        assert_eq!(values_only, values);
        assert!(notes.iter().all(|note| note != OUTLINES_LEFT_OUT));
        assert_eq!(notes_only[0], OUTLINES_LEFT_OUT);
        assert_eq!(notes_only[1..], notes);
    }
}
