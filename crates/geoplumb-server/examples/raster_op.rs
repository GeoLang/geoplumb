use std::path::Path;
use std::sync::Arc;

use geoplumb::caps::ValueKind;
use geoplumb::elements::CogSrc;
use geoplumb_server::raster_op::{
    OpRasters, OtherSource, RasterOpLimits, RasterOpRequest, RasterOpRun, other_rasters_of_op,
    value_kind_of_input,
};

fn opened(path: &str, kind: ValueKind) -> Arc<CogSrc<std::fs::File>> {
    Arc::new(CogSrc::open_file(Path::new(path), kind, None).unwrap())
}

#[tokio::main]
async fn main() {
    let arguments: Vec<String> = std::env::args().skip(1).collect();
    let [request, input, output, others @ ..] = arguments.as_slice() else {
        panic!("usage: raster_op <request.json> <input.tif> <output> [<id>=<other.tif> ...]");
    };
    let request = std::fs::read_to_string(request).unwrap();
    let request: RasterOpRequest = serde_json::from_str(&request).unwrap();
    let path_of = |id: &str| {
        let named = others.iter().filter_map(|other| other.split_once('='));
        let mut paths = named.filter(|(name, _)| *name == id).map(|(_, path)| path);
        paths
            .next()
            .unwrap_or_else(|| panic!("the op names the raster {id}: add {id}=<path>"))
    };
    let refused = |reason: String| -> ! {
        eprintln!("{reason}");
        std::process::exit(1)
    };
    let needed = other_rasters_of_op(&request.op).unwrap_or_else(|reason| refused(reason));
    let others = needed.into_iter().map(|needed| {
        let source = opened(path_of(&needed.id), needed.value_kind);
        let other = OtherSource {
            source,
            metres_per_height_unit: None,
        };
        (needed.id, other)
    });
    let kind = value_kind_of_input(&request.op).unwrap_or_else(|reason| refused(reason));
    let rasters = OpRasters::new(opened(input, kind), others.collect());
    let run = RasterOpRun::open(rasters, &request, RasterOpLimits::NONE)
        .unwrap_or_else(|refusal| refused(refusal.to_string()));
    eprintln!(
        "estimated {} MiB and {:.1} s",
        run.memory_bytes() >> 20,
        run.estimated_time().as_secs_f64()
    );
    let written = run.write(Path::new(output)).await;
    let summary = written.unwrap_or_else(|reason| refused(reason));
    println!("{}", serde_json::to_string(&summary).unwrap());
}
