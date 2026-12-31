use std::path::{Path, PathBuf};

use geoplumb_filegdb::Geodatabase;
use geoplumb_filegdb_wasm::{FeatureText, crs_candidates, listed_layers};
use serde_json::Value;

fn fixture_directory() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../geoplumb/tests/filegdb_fixture")
}

fn features(geodatabase: &Geodatabase<PathBuf>, layer: &str) -> Vec<Value> {
    let mut layer = FeatureText::new(geodatabase.table(layer).unwrap());
    let mut features = Vec::new();
    while let Some(text) = layer.next_features().unwrap() {
        features.extend(serde_json::from_str::<Vec<Value>>(&text).unwrap());
    }
    features
}

type Vertex = Vec<f64>;

#[derive(Default)]
struct WkbVertices {
    on_line: Vec<Vertex>,
    arcs: Vec<[Vertex; 3]>,
}

struct WkbReader<'a> {
    bytes: &'a [u8],
}

impl WkbReader<'_> {
    fn take<const N: usize>(&mut self) -> [u8; N] {
        let (taken, rest) = self.bytes.split_first_chunk::<N>().unwrap();
        self.bytes = rest;
        *taken
    }

    fn count(&mut self) -> usize {
        u32::from_le_bytes(self.take()) as usize
    }

    fn path(&mut self, point_count: usize, dimensions: usize) -> Vec<Vertex> {
        let (has_z, stored) = match dimensions {
            0 => (false, 2),
            1 => (true, 3),
            2 => (false, 3),
            _ => (true, 4),
        };
        (0..point_count)
            .map(|_| {
                let mut vertex: Vertex = (0..stored)
                    .map(|_| f64::from_le_bytes(self.take()))
                    .collect();
                vertex.truncate(if has_z { 3 } else { 2 });
                vertex
            })
            .collect()
    }

    fn geometry(&mut self, vertices: &mut WkbVertices) {
        assert_eq!(self.take(), [1]);
        let code = self.count();
        let (kind, dimensions) = (code % 1000, code / 1000);
        match kind {
            1 => vertices.on_line.extend(self.path(1, dimensions)),
            2 => {
                let count = self.count();
                vertices.on_line.extend(self.path(count, dimensions));
            }
            3 | 17 => {
                for _ in 0..self.count() {
                    let count = self.count();
                    vertices.on_line.extend(self.path(count, dimensions));
                }
            }
            8 => {
                let count = self.count();
                let path = self.path(count, dimensions);
                for arc in path.windows(3).step_by(2) {
                    vertices.arcs.push(arc.to_vec().try_into().unwrap());
                }
                vertices.on_line.extend(path.into_iter().step_by(2));
            }
            _ => {
                for _ in 0..self.count() {
                    self.geometry(vertices);
                }
            }
        }
    }
}

fn geopackage_vertices(hex: &str) -> WkbVertices {
    let blob: Vec<u8> = (0..hex.len())
        .step_by(2)
        .map(|at| u8::from_str_radix(&hex[at..at + 2], 16).unwrap())
        .collect();
    let envelope_bytes = [0, 32, 48, 48, 64][usize::from(blob[3] >> 1 & 7)];
    let mut vertices = WkbVertices::default();
    WkbReader {
        bytes: &blob[8 + envelope_bytes..],
    }
    .geometry(&mut vertices);
    vertices
}

fn collect_paths(coordinates: &Value, paths: &mut Vec<Vec<Vertex>>) {
    let list = coordinates.as_array().unwrap();
    if list[0].is_number() {
        let vertex = list.iter().map(|number| number.as_f64().unwrap()).collect();
        return paths.push(vec![vertex]);
    }
    if list[0][0].is_number() {
        let mut path = Vec::new();
        list.iter()
            .for_each(|vertex| collect_paths(vertex, &mut path));
        return paths.push(path.concat());
    }
    list.iter().for_each(|inner| collect_paths(inner, paths));
}

fn distance_to_segment(point: &Vertex, start: &Vertex, end: &Vertex) -> f64 {
    let (dx, dy) = (end[0] - start[0], end[1] - start[1]);
    let length_squared = dx * dx + dy * dy;
    let along = match length_squared == 0.0 {
        true => 0.0,
        false => ((point[0] - start[0]) * dx + (point[1] - start[1]) * dy) / length_squared,
    }
    .clamp(0.0, 1.0);
    (point[0] - start[0] - along * dx).hypot(point[1] - start[1] - along * dy)
}

fn assert_geometry(feature: &Value, hex: &str, context: &str) -> usize {
    let expected = geopackage_vertices(hex);
    let mut paths = Vec::new();
    collect_paths(&feature["geometry"]["coordinates"], &mut paths);
    let read = paths.concat();
    if expected.arcs.is_empty() {
        assert_eq!(read, expected.on_line, "{context}");
        return 0;
    }
    let mut remaining = read.iter();
    let mut last_found = None;
    for vertex in &expected.on_line {
        // the end of a segment is written again as the start of the next one
        if last_found == Some(vertex) {
            continue;
        }
        assert!(
            remaining.any(|other| other == vertex),
            "{context}: {vertex:?}"
        );
        last_found = Some(vertex);
    }
    for [start, middle, _] in &expected.arcs {
        let offset = paths
            .iter()
            .flat_map(|path| path.windows(2))
            .map(|segment| distance_to_segment(middle, &segment[0], &segment[1]))
            .fold(f64::INFINITY, f64::min);
        let radius_scale = (middle[0] - start[0]).hypot(middle[1] - start[1]);
        assert!(
            offset < 0.01 * radius_scale,
            "{context}: {offset} beside {middle:?}"
        );
    }
    expected.arcs.len()
}

#[test]
fn features_have_the_geometry_and_values_gdal_reads() {
    let text =
        std::fs::read_to_string(fixture_directory().join("geopackage_expected.json")).unwrap();
    let expected: Value = serde_json::from_str(&text).unwrap();
    let (mut compared_layers, mut compared_features, mut compared_arcs) = (0, 0, 0);
    for (name, layers) in expected.as_object().unwrap() {
        let geodatabase =
            Geodatabase::open(fixture_directory().join(format!("{name}.gdb"))).unwrap();
        for (layer, table) in layers.as_object().unwrap() {
            let columns: Vec<&str> = table["sql"]
                .as_str()
                .unwrap()
                .split('"')
                .skip(3)
                .step_by(2)
                .collect();
            let rows = table["rows"].as_array().unwrap();
            let read = features(&geodatabase, layer);
            assert_eq!(read.len(), rows.len(), "{name} {layer}");
            for (feature, row) in read.iter().zip(rows) {
                let context = format!("{name} {layer} {}", row[0]);
                assert_eq!(feature["id"], row[0], "{context}");
                for (column, value) in columns.iter().zip(row.as_array().unwrap()) {
                    if *column == "SHAPE" {
                        compared_arcs +=
                            assert_geometry(feature, value.as_str().unwrap(), &context);
                        continue;
                    }
                    let read_value = &feature["properties"][*column];
                    match (read_value.as_str(), value.as_str()) {
                        // geopackage datetimes in utc end in Z
                        (Some(read_text), Some(text)) => {
                            assert_eq!(read_text.replace("+00:00", "Z"), text, "{context}")
                        }
                        _ => assert_eq!(read_value, value, "{context} {column}"),
                    }
                }
                compared_features += 1;
            }
            compared_layers += 1;
        }
    }
    assert_eq!(
        (compared_layers, compared_features, compared_arcs),
        (21, 35, 34)
    );
}

#[test]
fn a_layer_lists_its_codes_before_its_wkt() {
    let geodatabase = Geodatabase::open(fixture_directory().join("compound.gdb")).unwrap();
    let geometry = geodatabase.table("gauges").unwrap().geometry.unwrap();
    let candidates = crs_candidates(&geometry.spatial_reference_candidates);
    assert_eq!(candidates[0], "EPSG:4269");
    assert!(candidates[1].starts_with("GEOGCS["), "{candidates:?}");
}

#[test]
fn layers_are_listed_with_their_table_file_and_whether_they_have_geometry() {
    let mut compared = 0;
    for name in ["fixture", "items"] {
        let directory = fixture_directory().join(format!("{name}.gdb"));
        let geodatabase = Geodatabase::open(directory.clone()).unwrap();
        for listed in listed_layers(&geodatabase) {
            let table_file = directory.join(&listed.table_file);
            assert!(table_file.is_file(), "{name} {}", listed.name);
            let table = geodatabase.table(&listed.name).unwrap();
            assert_eq!(
                listed.is_table_without_geometry,
                table.geometry.is_none(),
                "{name} {}",
                listed.name
            );
            compared += 1;
        }
    }
    assert_eq!(compared, 8);
}
