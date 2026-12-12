use std::path::Path;

use geoplumb::elements::Geodatabase;
use serde_json::Value;

fn fixture_dir() -> &'static Path {
    Path::new(concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/tests/filegdb_fixture"
    ))
}

#[test]
fn reads_multipatches_as_gdal_does() {
    let expected: Value = serde_json::from_str(
        &std::fs::read_to_string(fixture_dir().join("multipatch_expected.json")).unwrap(),
    )
    .unwrap();
    let geodatabase = Geodatabase::open(&fixture_dir().join("multipatch.gdb")).unwrap();
    let mut compared = 0;
    for (layer, expected_layer) in expected.as_object().unwrap() {
        let table = geodatabase.table(layer).unwrap();
        let geometry = table.geometry.as_ref().unwrap();
        assert_eq!(
            geometry.ogr_name(),
            expected_layer["layer_type"],
            "layer {layer}"
        );
        let features = expected_layer["features"].as_object().unwrap();
        assert_eq!(table.row_count(), features.len(), "layer {layer}");
        for row in table.rows() {
            let row = row.unwrap();
            let feature = &features[&row.object_id.to_string()];
            let shape = row.shape.unwrap();
            let wkb: String = shape
                .to_iso_wkb()
                .iter()
                .map(|byte| format!("{byte:02x}"))
                .collect();
            let context = format!("layer {layer} feature {}", row.object_id);
            assert_eq!(shape.ogr_name(), feature["type"], "{context}");
            assert_eq!(wkb, feature["wkb"], "{context}");
            compared += 1;
        }
    }
    assert_eq!(compared, 8);
}
