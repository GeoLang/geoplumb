use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{BuildingsPlan, RasterOpRequest};
use serde_json::json;
use terrano_core::CogReader;

#[tokio::main]
async fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [photo, model, parts, output] = arguments.as_slice() else {
        panic!("usage: find_buildings <photo.tif> <model.onnx> <parts directory> <output.geojson>");
    };
    let request = RasterOpRequest {
        op: json!({ "kind": "find_buildings" }),
        region: None,
        cell_size_metres: None,
        metres_per_height_unit: None,
    };
    let source = CogSrc::open_file(Path::new(photo), ValueKind::Continuous, None).unwrap();
    let stored = CogReader::open(std::fs::File::open(photo).unwrap()).unwrap();
    let stored_format = stored.levels()[0].sample_format();
    let plan = BuildingsPlan::new(Arc::new(source), stored_format, &request).unwrap();
    let run = plan.open(Path::new(model)).unwrap();
    println!("{} parts", run.parts());
    let summary = run
        .write(Path::new(parts), Path::new(output))
        .await
        .unwrap();
    println!("{}", serde_json::to_string(&summary).unwrap());
}
