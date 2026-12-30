use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::path::Path;
use std::sync::Arc;

use geoplumb::accuracy::{ClassPair, ConfusionMatrix, classes_under_labels};
use geoplumb::classifier::{
    ForestClassifier, LabelledSamples, PixelsUnderLabel, TrainingAccuracy, TrainingSamples,
    accuracy_on_held_out_labels, labelled_samples, train_forest,
};
use geoplumb::elements::Polygonize;
use geoplumb::export::ExportGrid;
use geoplumb::labels::Label;
use geoplumb::segmentation::{
    AreaLabels, LabelledSegments, SegmentationParameters, Segments, classify_segments,
    labelled_segments, samples_of_segments, segment_number_source, segments,
};
use geoplumb::{
    Chunk, Crs, Engine, Error, Graph, NodeId, Transform, VectorChunk, VectorFeature, WindowReq,
};
use serde::Serialize;
use serde_json::{Value, json};
use topoi_core::Coord;
use topoi_core::geojson::FeatureGeometry;

use super::class_shapes::{ClassCodes, ClassName, ClassShapes};
use super::cut_to_area::CutToArea;
use super::features::{check_outlines, in_lonlat};
use super::height_accuracy::check_points;
use super::other_rasters::{HeightUnit, KnownClasses};
use super::shapes::{ValuedShapes, lines_of};
use super::summary::{ClassArea, RasterOpSummary, square_metres_of_a_cell_by_row};
use super::{CACHE_BYTES, OpenedRaster, PreparedRaster, RasterOpResult, SolvedChain};

const TREES: u16 = 100;
const SEED: u64 = 0;
// 40000 cells of 9 classes give a map no better than a thousandth of the cells over 30000
const MOST_SAMPLES: usize = 30_000;
const MOST_SAMPLES_OF_A_CLASS: usize = 5000;

// about 50 MB of geojson
pub(super) const MOST_OBJECT_POINTS: f64 = 1e6;
pub(super) const OBJECT_TILE_PIXELS: usize = 256;
pub(super) const BYTES_FOR_PIECES: usize = 512 << 20;

fn bytes_per_piece(bands: usize) -> usize {
    // noise with a piece in each of a million cells took 135 bytes a piece with 1 band, 240 with 5 and 470 with 13
    150 + 32 * bands
}

fn most_pieces(bands: usize) -> u32 {
    (BYTES_FOR_PIECES / bytes_per_piece(bands)) as u32
}

#[derive(Debug)]
pub(super) enum ExamplesOp {
    LandCover {
        examples: ClassShapes,
    },
    ClassAccuracy {
        checks: ClassShapes,
    },
    HeightAccuracy {
        points: ValuedShapes,
        points_unit: HeightUnit,
    },
    Objects {
        radius: u32,
        range: f64,
        smallest: u32,
        examples: Option<ClassShapes>,
    },
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrainedClass {
    pub name: String,
    pub examples: usize,
    // cells, or objects
    pub samples: u64,
    // of the samples, classified by a forest that was not trained on the example they are in
    pub right_share: Option<f64>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct TrainingReport {
    pub classes: Vec<TrainedClass>,
    pub right_share: Option<f64>,
    pub notes: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct CheckedClass {
    pub name: String,
    // cells of the check places
    pub checked: u64,
    pub mapped: u64,
    // none when the map has the class at no check place
    pub precision: Option<f64>,
    // none when no check place has the class
    pub recall: Option<f64>,
}

fn plural(count: usize, one: &str, more: &str) -> String {
    match count {
        1 => format!("1 {one}"),
        count => format!("{count} {more}"),
    }
}

fn quoted(names: &[String]) -> String {
    let names: Vec<String> = names.iter().map(|name| format!("\"{name}\"")).collect();
    names.join(", ")
}

struct TrainingPlaces {
    codes: ClassCodes,
    labels: Vec<Label>,
}

impl ExamplesOp {
    pub(super) fn result(&self) -> RasterOpResult {
        match self {
            ExamplesOp::LandCover { .. } => RasterOpResult::Raster {
                is_categorical: true,
                bands: 1,
            },
            ExamplesOp::ClassAccuracy { .. }
            | ExamplesOp::HeightAccuracy { .. }
            | ExamplesOp::Objects { .. } => RasterOpResult::Features,
        }
    }

    pub(super) fn check(&self, raster: &OpenedRaster) -> Result<(), String> {
        let places = match self {
            ExamplesOp::LandCover { examples } => {
                ClassCodes::of_examples(examples)?;
                examples
            }
            ExamplesOp::ClassAccuracy { checks } => checks,
            ExamplesOp::HeightAccuracy { points, .. } => return check_points(points),
            ExamplesOp::Objects { examples: None, .. } => return Ok(()),
            ExamplesOp::Objects {
                examples: Some(examples),
                ..
            } => {
                ClassCodes::of_examples(examples)?;
                examples
            }
        };
        places.check_touches(&raster.extent, &raster.crs)
    }
}

impl TrainingPlaces {
    fn new(examples: &ClassShapes, crs: &Crs) -> Result<TrainingPlaces, String> {
        let codes = ClassCodes::of_examples(examples)?;
        Ok(TrainingPlaces {
            labels: examples.labels(&codes, crs)?,
            codes,
        })
    }

    fn name(&self, code: i32) -> String {
        let name = self.codes.name(code);
        name.expect("every code is of a class").to_string()
    }

    fn check_every_class(
        &self,
        has_samples: impl Fn(i32) -> bool,
        reason: &str,
    ) -> Result<(), String> {
        let codes = self.codes.codes().into_iter();
        let without: Vec<String> = codes
            .filter(|code| !has_samples(*code))
            .map(|code| self.name(code))
            .collect();
        match without.is_empty() {
            true => Ok(()),
            false => Err(format!("{}: {reason}", quoted(&without))),
        }
    }

    fn report(
        &self,
        samples_of_code: &BTreeMap<i32, u64>,
        accuracy: &TrainingAccuracy,
        samples_are: &str,
    ) -> TrainingReport {
        let classes = self.codes.codes().into_iter().map(|code| {
            let of_class = accuracy.per_class.iter();
            let mut right = of_class
                .filter(|of| i32::from(of.class) == code)
                .map(|of| of.accuracy);
            TrainedClass {
                name: self.name(code),
                examples: self.labels.iter().filter(|of| of.class == code).count(),
                samples: samples_of_code[&code],
                right_share: right.next(),
            }
        });
        let classes: Vec<TrainedClass> = classes.collect();
        TrainingReport {
            notes: notes_on_training(&classes, samples_are),
            classes,
            right_share: accuracy.overall,
        }
    }
}

fn notes_on_training(classes: &[TrainedClass], samples_are: &str) -> Vec<String> {
    const FEW_SAMPLES: u64 = 10;
    let names = |is_named: &dyn Fn(&TrainedClass) -> bool| -> Vec<String> {
        let classes = classes.iter().filter(|class| is_named(class));
        classes.map(|class| class.name.clone()).collect()
    };
    let mut notes = Vec::new();
    let once = names(&|class| class.right_share.is_none());
    if !once.is_empty() {
        notes.push(format!(
            "{}: these examples are not enough to say how well the class is found. It takes examples in at least two places, better ten.",
            quoted(&once)
        ));
    }
    let few = names(&|class| class.samples < FEW_SAMPLES);
    if !few.is_empty() {
        notes.push(format!(
            "{}: fewer than {FEW_SAMPLES} {samples_are} as examples. More of them make the map better.",
            quoted(&few)
        ));
    }
    notes
}

fn notes_on_cells(pixels: &[PixelsUnderLabel], what: &str) -> Vec<String> {
    let mut notes = Vec::new();
    let without_cells = pixels
        .iter()
        .filter(|under| under.with_values + under.without_values == 0);
    let without_cells = without_cells.count();
    if without_cells > 0 {
        notes.push(format!(
            "{without_cells} of {} {what} have no cell: they are outside the raster or the chosen area, or smaller than a cell.",
            pixels.len()
        ));
    }
    let without_values: u64 = pixels.iter().map(|under| under.without_values).sum();
    if without_values > 0 {
        notes.push(format!(
            "{without_values} cells of the {what} have no value in the raster and are not used."
        ));
    }
    notes
}

struct Trained {
    classifier: ForestClassifier,
    accuracy: TrainingAccuracy,
}

fn trained(samples: TrainingSamples) -> geoplumb::Result<Trained> {
    let accuracy = accuracy_on_held_out_labels(&samples, TREES, SEED)?;
    let classifier = train_forest(samples, TREES, SEED)?.classifier;
    Ok(Trained {
        classifier,
        accuracy,
    })
}

async fn on_a_thread_of_its_own<Found: Send + 'static>(
    compute: impl FnOnce() -> geoplumb::Result<Found> + Send + 'static,
) -> Result<Found, String> {
    let computed = tokio::task::spawn_blocking(compute).await;
    computed
        .map_err(|e| e.to_string())?
        .map_err(|e| e.to_string())
}

pub(super) struct ExamplesRun<'a> {
    pub(super) prepared: &'a PreparedRaster,
    pub(super) known: &'a KnownClasses,
    pub(super) crs: &'a Crs,
    pub(super) grid: &'a ExportGrid,
    pub(super) output: &'a Path,
}

// what is left to write as a raster
pub(super) struct MappedClasses {
    pub(super) chain: SolvedChain,
    pub(super) names: Vec<ClassName>,
    pub(super) training: TrainingReport,
}

pub(super) struct FoundFeatures {
    // in longitude and latitude
    pub(super) features: Vec<VectorFeature>,
    pub(super) summary: RasterOpSummary,
}

impl ExamplesRun<'_> {
    pub(super) fn image(&self) -> Result<SolvedChain, String> {
        let mut graph = Graph::new();
        let image = self.prepared.add_to(&mut graph, None)?;
        let area = self.grid.bbox();
        let node = graph.add_transform(image, Box::new(CutToArea { area }));
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        Ok(SolvedChain { engine, node })
    }

    pub(super) async fn land_cover(&self, examples: &ClassShapes) -> Result<MappedClasses, String> {
        let places = TrainingPlaces::new(examples, self.crs)?;
        let SolvedChain { engine, node } = self.image()?;
        let most_of_a_class =
            MOST_SAMPLES_OF_A_CLASS.min(MOST_SAMPLES / places.codes.codes().len());
        let LabelledSamples { samples, pixels } =
            labelled_samples(&engine, node, &places.labels, most_of_a_class, SEED)
                .await
                .map_err(|e| e.to_string())?;
        drop(engine);
        let mut cells: BTreeMap<i32, u64> = BTreeMap::new();
        for (label, under) in places.labels.iter().zip(&pixels) {
            *cells.entry(label.class).or_default() += under.with_values;
        }
        places.check_every_class(
            |code| cells[&code] > 0,
            "no cell with a value is under these examples. They are outside the raster or the chosen area, smaller than a cell, or on cells without a value",
        )?;
        let Trained {
            classifier,
            accuracy,
        } = on_a_thread_of_its_own(move || trained(samples)).await?;

        let mut graph = Graph::new();
        let image = self.prepared.add_to(&mut graph, None)?;
        // overviews have larger cells than those of the training
        let every_level = classifier.at_every_resolution();
        let node = graph.add_transform(image, Box::new(every_level));
        let engine = Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?;
        let mut training = places.report(&cells, &accuracy, "cells");
        training.notes.extend(notes_on_cells(&pixels, "examples"));
        if cells.values().any(|count| *count > most_of_a_class as u64) {
            training.notes.push(format!(
                "At most {most_of_a_class} cells of a class are used, drawn at random from all its examples."
            ));
        }
        Ok(MappedClasses {
            chain: SolvedChain { engine, node },
            names: places.codes.names(),
            training,
        })
    }

    fn examples_of_the_map(&self, examples: &Value) -> Result<Vec<Label>, String> {
        let ClassShapes(shapes) = serde_json::from_value(examples.clone())
            .map_err(|e| format!("the examples of the map cannot be read: {e}"))?;
        let geometries = shapes.geometries_in(self.crs)?.into_iter();
        Ok(geometries
            .map(|geometry| Label { geometry, class: 0 })
            .collect())
    }

    pub(super) async fn class_accuracy(
        &self,
        checks: &ClassShapes,
    ) -> Result<FoundFeatures, String> {
        let names = &self.known.names;
        let codes = ClassCodes::of_checks(checks, names);
        let labels = checks.labels(&codes, self.crs)?;
        let trained_on = self.known.examples.as_ref();
        let trained_on = trained_on.map(|examples| self.examples_of_the_map(examples));
        let trained_on = trained_on.transpose()?;
        let SolvedChain { engine, node } = self.image()?;
        let left_out = trained_on.as_deref().unwrap_or_default();
        let found = classes_under_labels(&engine, node, &labels, left_out, None)
            .await
            .map_err(|e| e.to_string())?;
        let cells_left_out: u64 = found.iter().map(|under| under.left_out).sum();
        let matrix = ConfusionMatrix::new(&labels, &found);
        let checked = matrix.reference_classes();
        let mapped = matrix.classified_classes();
        if checked.is_empty() {
            return Err(match cells_left_out {
                0 => "no cell of the map is under the check places: they are outside the map or the chosen area, smaller than a cell, or where the map has no class".to_string(),
                _ => "all check places are examples the map was made from, so they cannot say how good it is: take places that were not examples".to_string(),
            });
        }
        let name = |code: i32| {
            let of_map = names.iter().find(|name| name.value == f64::from(code));
            let name = of_map.map(|name| name.name.clone());
            name.or_else(|| codes.name(code).map(str::to_string))
                .unwrap_or_else(|| code.to_string())
        };
        let names_of = |codes: &BTreeSet<i32>| -> Vec<String> {
            codes.iter().map(|code| name(*code)).collect()
        };
        if checked.is_disjoint(&mapped) {
            return Err(format!(
                "the map has none of the classes of the check places there. The map has {}, the check places have {}: pick the column with the classes of the map",
                quoted(&names_of(&mapped)),
                quoted(&names_of(&checked))
            ));
        }

        let classes: BTreeSet<i32> = checked.union(&mapped).copied().collect();
        let measures = matrix.measures(&classes);
        let pixels = |reference, classified| {
            matrix.pixels(ClassPair {
                reference,
                classified,
            })
        };
        let table: Vec<Vec<u64>> = classes
            .iter()
            .map(|&reference| classes.iter().map(|&of| pixels(reference, of)).collect())
            .collect();
        let of_classes = measures.per_class.iter().enumerate().map(|(index, of)| {
            let checked: u64 = table[index].iter().sum();
            let mapped: u64 = table.iter().map(|row| row[index]).sum();
            CheckedClass {
                name: name(of.class),
                checked,
                mapped,
                precision: (mapped > 0).then_some(of.precision),
                recall: (checked > 0).then_some(of.recall),
            }
        });
        let of_classes: Vec<CheckedClass> = of_classes.collect();
        let cells: u64 = table.iter().flatten().sum();
        let places = found
            .iter()
            .filter(|under| !under.pixels.is_empty())
            .count();

        let mut notes = Vec::new();
        if cells_left_out > 0 {
            notes.push(format!(
                "{cells_left_out} cells of the check places were examples the map was made from. They are left out, since the map is right there more often than elsewhere."
            ));
        }
        if trained_on.is_none() {
            notes.push(
                "It is not known which examples this map was made from. If check places were among them, the numbers are too good."
                    .to_string(),
            );
        }
        if cells > places as u64 {
            notes.push(format!(
                "The {cells} cells lie in {}. Cells of one area are alike, so the numbers are less certain than so many cells suggest.",
                plural(places, "place", "places")
            ));
        }
        let without_cells = found
            .iter()
            .filter(|under| under.pixels.is_empty() && under.left_out == 0)
            .count();
        if without_cells > 0 {
            notes.push(format!(
                "{without_cells} of {} check places have no cell with a class.",
                labels.len()
            ));
        }
        let absent: BTreeSet<i32> = checked.difference(&mapped).copied().collect();
        if !absent.is_empty() {
            notes.push(format!(
                "The map has {} at none of the check places.",
                quoted(&names_of(&absent))
            ));
        }

        let features = checks.0.geometries().zip(&labels).zip(&found).enumerate();
        let features = features.map(|(index, ((geometry, label), under))| {
            let cells: u64 = under.pixels.values().sum();
            let right = under.pixels.get(&label.class).copied().unwrap_or_default();
            // the lower code of two with as many cells
            let most = under.pixels.iter().rev().max_by_key(|(_, cells)| **cells);
            let properties = [
                ("class", json!(name(label.class))),
                ("on_the_map", json!(most.map(|(code, _)| name(*code)))),
                ("result", json!(result_at_place(cells, right))),
                ("cells", json!(cells)),
                ("right_cells", json!(right)),
                ("left_out_cells", json!(under.left_out)),
            ];
            VectorFeature {
                id: index as u64 + 1,
                geometry: geometry.clone(),
                properties: properties
                    .map(|(name, value)| (name.to_string(), value))
                    .into(),
            }
        });
        Ok(FoundFeatures {
            features: features.collect(),
            summary: RasterOpSummary::Accuracy {
                right_share: measures.overall_accuracy,
                kappa: (classes.len() > 1).then_some(measures.kappa),
                cells,
                places,
                classes: of_classes,
                table,
                notes,
            },
        })
    }

    async fn cut(&self, parameters: SegmentationParameters) -> Result<Arc<Segments>, String> {
        let directory = self.output.parent().expect("the result is in a directory");
        let part_file = tempfile::tempfile_in(directory).map_err(|e| e.to_string())?;
        let SolvedChain { engine, node } = self.image()?;
        let cut = segments(&engine, node, None, parameters, part_file).await;
        cut.map(Arc::new).map_err(|error| match error {
            Error::TooManySegments { most } => format!(
                "the image falls into more than {most} pieces before the small ones are joined, which is the most: choose a larger difference, a larger cell size or a smaller area"
            ),
            error => error.to_string(),
        })
    }

    pub(super) async fn objects(
        &self,
        range: f64,
        smallest: u32,
        radius: u32,
        examples: Option<&ClassShapes>,
    ) -> Result<FoundFeatures, String> {
        let parameters = SegmentationParameters {
            radius,
            range,
            min_size: smallest,
            tile_pixels: OBJECT_TILE_PIXELS,
            most_segments: most_pieces(self.prepared.formats.len()),
        };
        let segments = self.cut(parameters).await?;
        if segments.count() == 0 {
            return Err("no cell of the area has a value in every band".to_string());
        }
        let grid = segments.image();
        let numbers = NumberedSegments::new(&segments)?;
        check_outlines(
            &numbers.engine,
            numbers.numbers,
            &grid,
            MOST_OBJECT_POINTS,
            "set a larger smallest object or a larger difference",
        )
        .await?;
        let classes = match examples {
            Some(examples) => {
                let places = TrainingPlaces::new(examples, self.crs)?;
                Some(classified_objects(places, &segments, &numbers).await?)
            }
            None => None,
        };
        let outlines = numbers.outlines(&grid, self.crs).await?;

        let square_metres_by_row = square_metres_of_a_cell_by_row(self.crs, &grid)?;
        let mut areas: BTreeMap<u8, f64> = BTreeMap::new();
        let mut features = Vec::with_capacity(outlines.len());
        for outline in outlines {
            let segment = outline.properties["value"]
                .as_u64()
                .expect("polygonize writes the number of the segment");
            let square_metres = segments.pixels(segment as usize) as f64
                * square_metres_by_row[middle_row(&outline.geometry, &grid)];
            let mut properties = properties_of_object(&segments, segment as usize);
            properties.insert("square_metres".to_string(), json!(square_metres));
            if let Some(classes) = &classes {
                let code = classes.codes[segment as usize - 1];
                *areas.entry(code).or_default() += square_metres;
                let class = classes.places.name(i32::from(code));
                properties.insert("class".to_string(), json!(class));
            }
            features.push(VectorFeature {
                id: segment,
                geometry: outline.geometry,
                properties,
            });
        }
        let areas = areas.into_iter().map(|(code, square_metres)| {
            let of_objects = classes.as_ref().expect("only classes have areas");
            ClassArea {
                value: f64::from(code),
                name: Some(of_objects.places.name(i32::from(code))),
                square_metres,
            }
        });
        Ok(FoundFeatures {
            summary: RasterOpSummary::Objects {
                count: features.len(),
                areas: areas.collect(),
                training: classes.as_ref().map(|classes| classes.training.clone()),
            },
            features: in_lonlat(features, self.crs)?,
        })
    }
}

fn result_at_place(cells: u64, right_cells: u64) -> &'static str {
    match right_cells {
        _ if cells == 0 => "not checked",
        0 => "wrong",
        right if right == cells => "right",
        _ => "partly right",
    }
}

// a cell of a raster in degrees is smaller toward a pole, and an object is small enough for the middle one
fn middle_row(outline: &FeatureGeometry, grid: &ExportGrid) -> usize {
    let ends = |(low, high): (f64, f64), coord: &Coord| (low.min(coord.y), high.max(coord.y));
    let (low, high) = lines_of(outline)
        .into_iter()
        .flatten()
        .fold((f64::INFINITY, f64::NEG_INFINITY), ends);
    let row = (grid.origin_y - (low + high) / 2.0) / grid.pixel_size;
    (row as usize).min(grid.rows - 1)
}

fn properties_of_object(segments: &Segments, segment: usize) -> HashMap<String, Value> {
    let mut properties = HashMap::from([("cells".to_string(), json!(segments.pixels(segment)))]);
    let of_bands = segments.means(segment).into_iter();
    for (index, (mean, variance)) in of_bands.zip(segments.variances(segment)).enumerate() {
        let band = index + 1;
        properties.insert(format!("mean_b{band}"), json!(mean));
        // the rounding of a sum of squares can leave less than 0
        let spread = variance.max(0.0).sqrt();
        properties.insert(format!("standard_deviation_b{band}"), json!(spread));
    }
    properties
}

struct NumberedSegments {
    engine: Engine,
    numbers: NodeId,
}

impl NumberedSegments {
    fn new(segments: &Arc<Segments>) -> Result<NumberedSegments, String> {
        let mut graph = Graph::new();
        let numbers = graph.add_source(segment_number_source(Arc::clone(segments)));
        Ok(NumberedSegments {
            engine: Engine::new(graph, CACHE_BYTES).map_err(|e| e.to_string())?,
            numbers,
        })
    }

    async fn outlines(&self, grid: &ExportGrid, crs: &Crs) -> Result<Vec<VectorFeature>, String> {
        // only outlines that cross from one block into another have to be joined, which takes the most memory
        const BLOCK_CELLS: usize = 2048;
        let mut fragments = Vec::new();
        for first_row in (0..grid.rows).step_by(BLOCK_CELLS) {
            for first_column in (0..grid.cols).step_by(BLOCK_CELLS) {
                let block = ExportGrid {
                    origin_x: grid.origin_x + first_column as f64 * grid.pixel_size,
                    origin_y: grid.origin_y - first_row as f64 * grid.pixel_size,
                    cols: BLOCK_CELLS.min(grid.cols - first_column),
                    rows: BLOCK_CELLS.min(grid.rows - first_row),
                    ..*grid
                };
                let window = WindowReq {
                    bbox: block.bbox(),
                    resolution: grid.pixel_size,
                    time: None,
                };
                let numbers = self.engine.pull(self.numbers, window).await;
                let outlines = numbers
                    .and_then(|numbers| Polygonize::default().compute(&window, &numbers))
                    .and_then(Chunk::into_vector);
                fragments.extend(outlines.map_err(|e| e.to_string())?.features);
            }
        }
        let whole = VectorChunk::new(fragments, grid.bbox(), grid.pixel_size, crs.clone());
        Ok(whole.dissolve().features)
    }
}

struct ClassedObjects {
    places: TrainingPlaces,
    // of each segment
    codes: Vec<u8>,
    training: TrainingReport,
}

async fn classified_objects(
    places: TrainingPlaces,
    segments: &Arc<Segments>,
    numbers: &NumberedSegments,
) -> Result<ClassedObjects, String> {
    let labelled = labelled_segments(
        &numbers.engine,
        numbers.numbers,
        segments,
        &places.labels,
        AreaLabels::MostlyCoveredOrAround,
    );
    let labelled: LabelledSegments = labelled.await.map_err(|e| e.to_string())?;
    let mut objects: BTreeMap<i32, u64> = BTreeMap::new();
    for of_segment in labelled.segments.values() {
        *objects.entry(i32::from(of_segment.class)).or_default() += 1;
    }
    places.check_every_class(
        |code| objects.contains_key(&code),
        "no object belongs to these examples. They are outside the raster or the chosen area, on cells without a value, or each lies on several objects: take points, or larger areas",
    )?;
    if labelled.segments.len() > MOST_SAMPLES {
        return Err(format!(
            "the examples cover {} objects, and the most is {MOST_SAMPLES}: use fewer or smaller areas",
            labelled.segments.len()
        ));
    }
    let samples = samples_of_segments(segments, &labelled);
    let cut = Arc::clone(segments);
    let (accuracy, classes) = on_a_thread_of_its_own(move || {
        let accuracy = accuracy_on_held_out_labels(&samples, TREES, SEED)?;
        let classes = classify_segments(&cut, samples, TREES, SEED)?;
        Ok((accuracy, classes.classes))
    })
    .await?;
    let mut training = places.report(&objects, &accuracy, "objects");
    let of_two = labelled.of_two_classes.len();
    if of_two > 0 {
        training.notes.push(format!(
            "Left out as examples: {} that examples of two classes lie on.",
            plural(of_two, "object", "objects")
        ));
    }
    Ok(ClassedObjects {
        codes: classes,
        training,
        places,
    })
}
